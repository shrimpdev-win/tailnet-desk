// The browser preview must treat connections, virtual displays and transfers like the app does.
'use strict';
const assert = require('node:assert/strict');
const { origin, launch, context, until, chosen } = require('./browser-support.cjs');

const errors = [];
let session = 0;

async function viewer(ctx, params = '', id = 'sess-mock-' + ++session) {
  const p = await ctx.newPage();
  await p.goto(origin + '/viewer.html?mock=1&sessionId=' + id + '&lang=ko' + params);
  await p.waitForFunction(() => window.TD?.viewerState?.().canInput);
  await p.evaluate(sid => {
    window.sid = sid;
    window.call = (cmd, args = {}) => TD.mock.invoke(cmd, { sessionId: sid, ...args }).then(value => ({ value }), error => ({ error: String(error) }));
  }, id);
  return Object.assign(p, { sid: id });
}
async function launcher(ctx) {
  const p = await ctx.newPage();
  await p.goto(origin + '/index.html?mock=1&lang=ko');
  await p.waitForFunction(() => window.TD?.mock && !document.body.classList.contains('is-loading'));
  return p;
}
const add = (p, width = 1280, height = 720) => p.evaluate(size => call('add_virtual_monitor', { ...size, refreshHz: 60 }), { width, height });
const info = p => p.evaluate(async () => (await call('get_session_info')).value);
const state = (p, id) => p.evaluate(sid => TD.parseJSON(localStorage.getItem('td.mock.sessions') || '{}')[sid]?.state, id);

// 12-5: a window that showed only the removed display takes one that is left.
async function removingTheShownDisplay(ctx) {
  const p = await viewer(ctx, '&remotevdd=1&monitors=1&monitorId=1');
  await add(p);
  await p.evaluate(() => call('set_window_monitors', { monitorIds: [2] }));
  assert.deepEqual((await info(p)).windowMonitors, [2]);
  assert.deepEqual(await p.evaluate(() => call('remove_virtual_monitor', { monitorId: 2 })), { value: true });
  assert.deepEqual((await info(p)).windowMonitors, [1]);
  // A frame comes only when something on the display has changed.
  await until(p, async () => (await TD.mock.invoke('poll_viewer_frame', { sessionId: sid, monitorId: 1 })).byteLength > 0);
  await p.waitForFunction(() => TD.viewerState().canInput);
}

// 12-6: the next display gets the same number, but not the old size.
async function sameNumberNewDisplay(ctx) {
  const p = await viewer(ctx, '&remotevdd=1&monitors=1&monitorId=1');
  await add(p, 1280, 720);
  await p.evaluate(() => call('set_window_monitors', { monitorIds: [1, 2] }));
  await p.evaluate(() => call('list_remote_display_modes', { monitorId: 2 }));
  await p.evaluate(() => TD.mock.invoke('poll_viewer_frame', { sessionId: sid, monitorId: 2 }));
  await p.evaluate(() => call('remove_virtual_monitor', { monitorId: 2 }));
  await add(p, 1920, 1080);
  await p.evaluate(() => call('set_window_monitors', { monitorIds: [1, 2] }));
  const { value } = await p.evaluate(() => call('list_remote_display_modes', { monitorId: 2 }));
  assert.deepEqual([value.current.width, value.current.height], [1920, 1080]);
  const size = await p.evaluate(async () => {
    // The viewer asks too, so an answer can be empty. The test ends by itself if no frame ever comes.
    for (const end = Date.now() + 10000; Date.now() < end; await new Promise(requestAnimationFrame)) {
      const frame = await TD.mock.invoke('poll_viewer_frame', { sessionId: sid, monitorId: 2 });
      if (frame.byteLength) return TD.frame.parseFrame(frame);
    }
    throw new Error('no frame of the new display');
  });
  assert.deepEqual([size.width, size.height], [1920, 1080]);
}

// 12-7: the viewer hears that the change of the removed display is over.
async function removingWhileAModeWaits(ctx) {
  const p = await viewer(ctx, '&remotevdd=1&monitors=1&monitorId=1&confirmMs=700');
  await add(p, 1920, 1080);
  const set = await p.evaluate(async () => {
    window.changes = [];
    TD.mock.listen('tailnet://display-mode-changed', x => changes.push(x));
    const { value } = await call('set_remote_display_mode', { monitorId: 2, width: 1280, height: 720, refreshHz: 60 });
    changes.length = 0;
    await call('remove_virtual_monitor', { monitorId: 2 }); // right away: the time to confirm goes on
    return value;
  });
  assert.equal(set.pendingConfirm, true);
  await p.waitForTimeout(900);
  const seen = await p.evaluate(() => changes.map(x => [x.requestId, x.monitorId, x.ok, x.pendingConfirm, x.code]));
  assert.deepEqual(seen, [[set.requestId, 2, false, false, 'unknownMonitor']]);
  // The next change is not refused because of the one that ended.
  const next = await p.evaluate(async () => (await call('set_remote_display_mode', { monitorId: 1, width: 1280, height: 720, refreshHz: 60 })).value);
  assert.equal(next.code, null);
}

// 12-10: the app refuses to remove the primary or the only display.
async function primaryStays(ctx) {
  const p = await ctx.newPage();
  await p.goto(origin + '/viewer.html?mock=1&sessionId=sess-mock-primary&lang=ko&peer=hT0v8CCNTRL&nomon=1&remotevdd=1');
  await p.waitForFunction(() => window.TD?.mock?.invoke && TD.viewerState);
  const refused = await p.evaluate(async () => {
    const invoke = (cmd, args) => TD.mock.invoke(cmd, { sessionId: 'sess-mock-primary', ...args });
    await invoke('add_virtual_monitor', { width: 1280, height: 720, refreshHz: 60 });
    return invoke('remove_virtual_monitor', { monitorId: 1 }).then(() => null, String);
  });
  assert.match(refused, /^\[td:vdd\.primaryMonitor\]/);
}

// 12-14: each local virtual display has a number of its own.
async function localNumbers(ctx) {
  const p = await ctx.newPage();
  await p.goto(origin + '/index.html?mock=1&lang=ko&vdd=ready');
  await p.waitForFunction(() => window.TD?.mock && !document.body.classList.contains('is-loading'));
  const ids = await p.evaluate(async () => {
    Math.random = () => 0.5;
    const managed = async () => (await TD.mock.invoke('get_app_state')).virtualDisplay.managedMonitorIds.slice();
    const first = await managed();
    const add = () => TD.mock.invoke('add_virtual_monitor', { width: 1280, height: 720, refreshHz: 60 });
    await add(); await add();
    const both = await managed();
    // Removing an older one must not free a number that is still in use.
    await TD.mock.invoke('remove_virtual_monitor', { monitorId: both.at(-2) });
    await add();
    const after = await managed();
    await TD.mock.invoke('remove_virtual_monitor', { monitorId: after.at(-1) });
    return { first, both, after, last: await managed() };
  });
  assert.equal(new Set(ids.both).size, ids.first.length + 2);
  assert.equal(new Set(ids.after).size, ids.after.length);
  assert.deepEqual(ids.last, ids.after.slice(0, -1));
}

// 12-3: a session that is reconnecting still holds its PC, so the app refuses a second one.
async function reconnectingIsConnected(ctx) {
  const p = await launcher(ctx);
  const result = await p.evaluate(async () => {
    const { tailnet } = await TD.mock.invoke('get_app_state');
    const peer = tailnet.peers.find(x => x.online && !x.screenLocked);
    const connect = () => TD.mock.invoke('connect_peer', { request: { peerId: peer.peerId, mode: 'unattendedPin', pin: '482913' } });
    const first = await connect();
    TD.mock.simulateReconnect(first.sessionId, { ms: 60000 });
    const app = await TD.mock.invoke('get_app_state');
    const second = await connect().then(() => 'connected', String);
    return { first: first.sessionId, second, shown: app.viewerSessions.map(x => [x.sessionId, x.state]) };
  });
  assert.equal(result.second, 'Viewer unavailable or already connected');
  assert.deepEqual(result.shown, [[result.first, 'reconnecting']]);
}

// 12-11: a transfer ends with its connection.
async function transferEndsWithItsConnection(ctx) {
  for (const ending of ['disconnect', 'reconnect']) {
    const p = await viewer(ctx);
    const state = await p.evaluate(async how => {
      await call('send_file_to_peer', { localPath: 'C:\\big.zip' });
      await new Promise(done => setTimeout(done, 250));
      if (how === 'disconnect') await call('disconnect_session'); else TD.mock.simulateReconnect(sid, { ms: 60000 });
      return (await call('list_session_transfers')).value[0].state;
    }, ending);
    assert.equal(state, 'cancelled', ending);
  }
}

async function copiedFileGrants(ctx) {
  const p = await viewer(ctx);
  const result = await p.evaluate(async () => {
    const copy = TD.mock.simulateCopiedFiles;
    const prepare = () => TD.ipc.prepareCopiedFiles(sid);
    const send = ticket => TD.ipc.sendCopiedFiles(sid, ticket);
    const code = promise => promise.then(() => 'unexpected success', e => String(e).split(']')[0]);
    const rejected = [await code(prepare())];
    copy(['ok.txt', 'NUL.txt']);
    rejected.push(await code(prepare()));
    copy(Array.from({ length: 9 }, (_, i) => i + '.txt'));
    rejected.push(await code(prepare()));
    const names = ['보고서.pdf', 'notes.zip'];
    copy(names);
    const stale = [];
    const cancelled = await prepare();
    const discarded = await TD.ipc.discardCopiedFiles(sid, cancelled.ticket);
    stale.push(await code(send(cancelled.ticket)));
    for (const change of [
      () => copy(names),
      () => copy([]),
      () => { TD.mock.simulateHostPrivacy(sid, true); TD.mock.simulateHostPrivacy(sid, false); },
      () => { TD.mock.simulateDesktop(sid, 'desktopHeld'); TD.mock.simulateDesktop(sid, 'ready'); },
      async () => {
        for (const viewOnly of [true, false]) await TD.ipc.sendSessionControl(sid, { kind: 'setViewOnly', viewOnly });
      },
    ]) {
      copy(names);
      const { ticket } = await prepare();
      await change();
      stale.push(await code(send(ticket)));
    }
    const now = Date.now;
    try {
      const start = now();
      Date.now = () => start;
      const { ticket } = await prepare();
      Date.now = () => start + 10000;
      stale.push(await code(send(ticket)));
    } finally { Date.now = now; }
    const old = await prepare(), current = await prepare();
    await TD.ipc.discardCopiedFiles(sid, old.ticket);
    stale.push(await code(send(old.ticket)));
    stale.push(await code(TD.ipc.sendCopiedFiles(sid + '-other', current.ticket)));
    const before = (await TD.ipc.listSessionTransfers(sid)).length;
    current.files[0].name = 'edited.txt';
    const jobs = await send(current.ticket);
    stale.push(await code(send(current.ticket)));
    copy(Array.from({ length: 7 }, (_, i) => 'pending-' + i + '.txt'));
    const busy = await code(send((await prepare()).ticket));
    return { rejected, discarded, stale, busy, before, files: old.files,
      sent: jobs.map(({ fileName, totalBytes }) => ({ name: fileName, sizeBytes: totalBytes })),
      after: (await TD.ipc.listSessionTransfers(sid)).length };
  });
  assert.deepEqual(result.rejected, ['empty', 'unsupported', 'limit'].map(x => '[td:clipboardFiles.' + x));
  assert.equal(result.discarded, null);
  assert.deepEqual(result.stale, Array(10).fill('[td:clipboardFiles.changed'));
  assert.equal(result.busy, 'File transfer busy');
  assert.deepEqual([result.before, result.after], [0, 2]);
  assert.deepEqual(result.files.map(f => f.name), ['보고서.pdf', 'notes.zip']);
  assert.deepEqual(result.sent, result.files);
}

// 12-1: a magnifier saved by a viewer leaves the clipboard of every other connection alone.
async function magnifierOnly(ctx) {
  const a = await viewer(ctx), b = await viewer(ctx);
  // The writer's reply can precede the storage event in the other viewer.
  await b.evaluate(() => {
    window.loupeChanges = [];
    TD.mock.listen('tailnet://ui-preferences-changed', prefs => loupeChanges.push(prefs.loupeShape));
  });
  const saved = await a.evaluate(async () => {
    await call('set_clipboard_sync', { enabled: false });
    const prefs = await TD.mock.invoke('get_ui_preferences');
    return TD.mock.invoke('update_ui_preferences', { prefs: { ...prefs, loupeShape: 'circle', theme: 'light' } });
  });
  assert.equal(saved.clipboardAutoSync, false); // of this window
  await b.waitForFunction(() => loupeChanges.includes('circle'));
  const other = await b.evaluate(() => TD.mock.invoke('get_ui_preferences'));
  assert.deepEqual([other.loupeShape, other.clipboardAutoSync, other.theme === 'light'], ['circle', true, false]);
}

// 12-12: the other window of the session shows the new quality.
async function qualityInBothWindows(ctx) {
  const id = 'sess-mock-' + ++session;
  const a = await viewer(ctx, '&monitors=2&monitorId=1', id), b = await viewer(ctx, '&monitors=2&monitorId=2', id);
  await b.evaluate(() => { window.told = []; TD.mock.listen('tailnet://session-state', x => told.push([x.quality, x.targetFps])); });
  await a.evaluate(() => call('send_session_control', { command: { kind: 'setQuality', profile: 'sharpText', targetFps: 30 } }));
  await b.waitForFunction(() => told.some(([quality, fps]) => quality === 'sharpText' && fps === 30));
}

// 12-2: closing the viewer in the browser ends the session, reloading it does not.
async function closingTheTab(ctx) {
  const home = await launcher(ctx);
  const p = await viewer(ctx);
  await p.reload();
  await p.waitForFunction(() => window.TD?.viewerState?.().canInput);
  await home.waitForTimeout(3500);
  assert.equal(await state(home, p.sid), 'connected');
  await p.close({ runBeforeUnload: true });
  await home.waitForFunction(id => TD.parseJSON(localStorage.getItem('td.mock.sessions'))[id].state === 'disconnected', p.sid);
}

// The service counts the virtual displays of this PC again after each change.
async function countingLocalDisplays(ctx) {
  const p = await ctx.newPage();
  await p.goto(origin + '/index.html?mock=1&lang=ko&vdd=ready');
  await p.waitForFunction(() => window.TD?.mock && !document.body.classList.contains('is-loading'));
  const seen = await p.evaluate(async () => {
    const list = [];
    const look = async () => { const { managedMonitorIds: ids, canAdd, canRemove } = await TD.mock.invoke('get_virtual_display_status'); list.push([ids.length, canAdd, canRemove]); return ids; };
    await look();
    for (let n = 0; n < 4; n++) await TD.mock.invoke('add_virtual_monitor', { width: 1280, height: 720, refreshHz: 60 });
    for (const monitorId of await look()) await TD.mock.invoke('remove_virtual_monitor', { monitorId });
    await look();
    return list;
  });
  assert.deepEqual(seen, [[0, true, false], [4, false, true], [0, true, false]]);
}

// A changed settings protection ends every unlock. The same one again does not.
async function newProtectionLocks(ctx) {
  const p = await launcher(ctx);
  const seen = await p.evaluate(async () => {
    const list = [];
    const save = async (remote, local) => {
      const { policy } = await TD.mock.invoke('get_settings_protection');
      const done = await TD.mock.invoke('set_settings_protection', { fromService: true, expectedRevision: policy.revision, remote, local });
      list.push([done.policy.revision - policy.revision, done.access.gate.state, !!done.access.leaseActive]);
    };
    await save('trustedOnly', 'pinOnly');
    await TD.mock.invoke('unlock_settings', { fromService: true, pin: '849271' });
    await save('trustedOnly', 'pinOnly');
    await save('trustedOnly', 'off');
    return list;
  });
  assert.deepEqual(seen, [[1, 'authenticationRequired', false], [0, 'allowed', true], [1, 'allowed', false]]);
}
// An option of the host that another window changes is an option of the host here too.
async function optionsFromAnotherWindow(ctx) {
  const p = await launcher(ctx), other = await launcher(ctx);
  const read = page => page.evaluate(async () => (await TD.mock.invoke('get_app_state')).host);
  await p.evaluate(() => { window.heard = []; TD.mock.listen('tailnet://host-state-changed', host => heard.push(host)); });
  for (const option of ['shareClipboardToViewer', 'autoCreateVddOnHeadless', 'allowRemoteVddControl', 'cleanupTempVddOnDisconnect']) {
    const before = await read(p);
    await p.evaluate(() => heard.splice(0));
    await other.evaluate(([option, enabled]) => TD.mock.invoke('set_host_option', { option, enabled }), [option, !before[option]]);
    await p.waitForFunction(() => heard.length > 0);
    const after = await read(p), [told] = await p.evaluate(() => heard);
    assert.deepEqual([after[option], told[option], told.state], [!before[option], !before[option], after.state], option);
    assert.notEqual(after.state, before.state, option);
    // Hosting is not started with what was on show before.
    const refused = await p.evaluate(state => TD.mock.invoke('set_host_enabled', { enabled: true, state }).then(() => null, String), before.state);
    assert.match(refused, /host\.stateChanged/, option);
  }
  // Any other preference says nothing about the host.
  const { state } = await read(p);
  await p.evaluate(() => { heard.splice(0); window.prefs = 0; TD.mock.listen('tailnet://ui-preferences-changed', () => { prefs += 1; }); });
  await other.evaluate(async () => TD.mock.invoke('update_ui_preferences', { prefs: { ...await TD.mock.invoke('get_ui_preferences'), closeToTray: false } }));
  await p.waitForFunction(() => prefs > 0);
  assert.deepEqual([await p.evaluate(() => heard.length), (await read(p)).state], [0, state]);
}
// What the launcher hears about the host and the preferences, and when.
async function hostTellsItsWindows(ctx) {
  const p = await launcher(ctx);
  const seen = await p.evaluate(async () => {
    const heard = [], ask = (cmd, args) => TD.mock.invoke(cmd, args).then(value => { heard.push('answer'); return value; }, error => String(error));
    TD.mock.listen('tailnet://host-state-changed', host => heard.push(host.enabled));
    const { state } = (await TD.mock.invoke('get_app_state')).host;
    const wrong = [await ask('set_host_enabled', { enabled: true, state: Number(state) || 1 }), await ask('set_pre_login_access', { enabled: true, state: {} })];
    const order = [], START = { enabled: true };
    for (const [cmd, args] of [['set_host_enabled', { enabled: false }], ['set_unattended_pin', { enabled: true, pin: '849271' }],
      ['set_host_enabled', { enabled: true, state: null }], ['set_host_enabled', START], ['set_host_firewall', { enabled: false }]]) {
      const now = (await TD.mock.invoke('get_app_state')).host.state;
      heard.length = 0;
      const answer = await ask(cmd, args === START ? { ...args, state: now } : args);
      order.push([cmd, ...heard.slice(-2), typeof answer === 'string' ? answer.split(']')[0] : 'ok']);
    }
    // A time that passes while hosting is off is gone. The state then has another name.
    const read = async () => { const { hostDisarmAtUnix, state } = (await TD.mock.invoke('get_app_state')).host; return [hostDisarmAtUnix, state]; };
    await TD.mock.invoke('set_host_disarm_at', { disarmAtUnix: Math.floor(Date.now() / 1000) + 1 });
    await TD.mock.invoke('set_host_enabled', { enabled: false });
    const set = await read();
    await new Promise(resolve => setTimeout(resolve, 2100));
    const passed = await read();
    // The folder is only in the answer.
    let told;
    TD.mock.listen('tailnet://ui-preferences-changed', prefs => { told = prefs.fileReceiveDir; });
    const dir = await TD.mock.invoke('pick_file_receive_dir');
    const saved = await TD.mock.invoke('set_file_receive_dir', { dir });
    return { order, wrong, set: set[0] > 0, passed: passed[0], renamed: set[1] !== passed[1], told, saved: saved.fileReceiveDir === dir };
  });
  const no = cmd => 'invalid args `state` for command `' + cmd + '`';
  assert.deepEqual(seen, {
    order: [['set_host_enabled', false, 'answer', 'ok'], ['set_unattended_pin', false, 'answer', 'ok'], ['set_host_enabled', false, '[td:host.stateChanged'],
      ['set_host_enabled', true, 'answer', 'ok'], ['set_host_firewall', true, 'answer', 'ok']],
    wrong: [no('set_host_enabled'), no('set_pre_login_access')], set: true, passed: null, renamed: true, told: null, saved: true,
  });
}

(async () => {
  const browser = await launch();
  try {
    // TND_CASE=<function name> runs a single case while working on it.
    const runs = [removingTheShownDisplay, sameNumberNewDisplay, removingWhileAModeWaits, primaryStays, localNumbers,
      reconnectingIsConnected, transferEndsWithItsConnection, copiedFileGrants, magnifierOnly, qualityInBothWindows, closingTheTab, countingLocalDisplays, newProtectionLocks, hostTellsItsWindows, optionsFromAnotherWindow];
    await Promise.all(chosen(runs).map(async run => {
      const ctx = await context(browser, errors);
      try { await run(ctx); } catch (e) { e.message = run.name + ': ' + e.message; throw e; } finally { await ctx.close(); }
    }));
    assert.deepEqual(errors, []);
  } finally {
    if (errors.length) console.error(errors);
    await browser.close();
  }
})().catch(e => { console.error(e); process.exitCode = 1; });

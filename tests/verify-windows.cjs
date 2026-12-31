'use strict';

const assert = require('node:assert/strict');
const { evaluate, desktopProfile } = require('../scripts/verify/windows.cjs');

const expected = {
  role: 'service', version: '1.5.0', appSha256: 'a'.repeat(64), serviceSha256: 'b'.repeat(64),
  minScreens: 2, scales: [100, 150], minFreeMiB: 2048, freshClipboard: true,
};
const snapshot = {
  status: 'ok', windowsVersion: '10.0.26100', gpuDrivers: ['32.0.15.1234'],
  app: { state: 'running', version: '1.5.0', sha256: expected.appSha256.toUpperCase() },
  service: { state: 'running', version: '1.5.0', sha256: expected.serviceSha256 },
  screens: [
    { width: 3840, height: 2160, dpi: 144, scale: 150 },
    { width: 1920, height: 1080, dpi: 96, scale: 100 },
  ],
  interactive: true, foreground: true, inputDown: false, clipboard: 'empty', freeMiB: 2048,
};

function check(pass, evidence = {}, options = {}) {
  const issues = evaluate({ ...snapshot, ...evidence }, { ...expected, ...options });
  assert.ok(Array.isArray(issues) && issues.every(issue => typeof issue === 'string' && issue.length));
  assert.equal(issues.length === 0, pass, JSON.stringify({ evidence, options, issues }));
}

check(true);
assert.ok(evaluate(null, expected).length);
assert.ok(evaluate(snapshot, null).length);
for (const key of Object.keys(snapshot)) check(false, { [key]: undefined });
for (const name of ['app', 'service']) {
  for (const change of [
    { state: 'unknown' }, { state: 'absent' }, { state: 'stopped' }, { version: '1.4.3' },
    { sha256: 'c'.repeat(64) }, { sha256: null }, { version: undefined },
  ]) check(false, { [name]: { ...snapshot[name], ...change } });
}

const app = { role: 'app', serviceSha256: undefined };
const viewer = { role: 'viewer', serviceSha256: undefined };
check(false, {}, app);
check(true, {}, viewer);
for (const role of [app, viewer]) {
  check(true, { service: { state: 'absent' } }, role);
  check(true, { service: { state: 'stopped' } }, role);
  check(false, { service: { state: 'unknown' } }, role);
}
check(false, { service: { ...snapshot.service, sha256: null } }, viewer);
check(true, { clipboard: 'present' }, { freshClipboard: false });
check(false, { clipboard: 'unknown' }, { freshClipboard: false });
for (const bad of [
  { status: 'unsupported' }, { status: 'unavailable' }, { interactive: false }, { foreground: false },
  { inputDown: true }, { inputDown: null }, { clipboard: 'present' }, { freeMiB: 2047 },
  { freeMiB: Infinity }, { windowsVersion: 'unknown' }, { gpuDrivers: [] }, { gpuDrivers: [null] },
  { screens: [] }, { screens: [null] }, { screens: [snapshot.screens[0], snapshot.screens[0]] },
]) check(false, bad);
for (const bad of [{ dpi: 96 }, { scale: 0 }, { height: null }, { width: -1 }]) {
  check(false, { screens: [{ ...snapshot.screens[0], ...bad }, snapshot.screens[1]] });
}
for (const invalid of [
  { role: 'host' }, { serviceSha256: undefined }, { appSha256: 'x'.repeat(64) },
  { minScreens: 0 }, { minScreens: 3 }, { scales: [100, 100] }, { scales: ['150'] },
  { minFreeMiB: NaN }, { freshClipboard: 'false' }, { version: '' },
]) check(false, {}, invalid);

const primary = { x: 0, y: 0, ...snapshot.screens[0] };
const left = { x: -1920, y: -100, ...snapshot.screens[1] };
const desktop = {
  status: 'ok', elevated: false, interactive: true, foreground: true, inputDown: false,
  windowsVersion: snapshot.windowsVersion, gpuDrivers: ['32.0.15.1234', '31.0.1'],
  freeMiB: 2048, screens: [primary, left],
};
const ready = { profile: {
  windowsVersion: snapshot.windowsVersion, gpuDrivers: ['31.0.1', '32.0.15.1234'], screens: [left, primary],
} };
assert.deepEqual(desktopProfile(desktop, 2), ready);
assert.deepEqual(desktop.screens, [primary, left]);
assert.deepEqual(desktop.gpuDrivers, ['32.0.15.1234', '31.0.1']);
assert.deepEqual(desktopProfile({
  ...snapshot, ...desktop, freeMiB: 8192, gpuDrivers: desktop.gpuDrivers.toReversed(),
  screens: [{ ...left, deviceId: 'ignored' }, primary], windowName: 'ignored',
}, 1), ready);
const above = { ...left, x: 0, y: -1080 };
assert.deepEqual(desktopProfile({ ...desktop, screens: [primary, above] }, 2).profile.screens, [above, primary]);

for (const minimum of [undefined, null, 0, -1, 1.5, '2', Infinity]) {
  assert.deepEqual(desktopProfile(desktop, minimum), { issue: 'invalid-min-screens' });
}
assert.deepEqual(desktopProfile(null, 1), { issue: 'probe-unavailable' });
for (const [issue, changes] of [
  ['unsupported-platform', { status: 'unsupported' }],
  ['probe-unavailable', { status: 'unavailable' }],
  ['elevated', { elevated: true }],
  ['elevation-unknown', { elevated: undefined }],
  ['elevation-unknown', { elevated: 'false' }],
  ['desktop-unready', { interactive: false }],
  ['desktop-unready', { foreground: null }],
  ['input-held-or-unknown', { inputDown: true }],
  ['input-held-or-unknown', { inputDown: null }],
  ['memory-unavailable', { freeMiB: 0 }],
  ['invalid-versions', { windowsVersion: 'unknown' }],
  ['invalid-versions', { gpuDrivers: [] }],
  ['invalid-versions', { gpuDrivers: ['1.2.3', null] }],
  ['invalid-screens', { screens: [] }],
  ['invalid-screens', { screens: [primary, null] }],
  ['invalid-screens', { screens: snapshot.screens }],
  ['overlapping-screens', { screens: [primary, primary] }],
  ['overlapping-screens', { screens: [primary, { ...left, x: -1919 }] }],
  ['insufficient-screens', { screens: [primary] }],
]) {
  assert.deepEqual(desktopProfile({ ...desktop, ...changes }, 2), { issue });
}
for (const change of [
  { x: 0.5 }, { y: null }, { x: 2147483647 }, { width: 0 }, { height: -1 },
  { dpi: 0 }, { dpi: 120 }, { scale: '150' }, { scale: 100 },
]) {
  assert.deepEqual(desktopProfile({ ...desktop, screens: [{ ...primary, ...change }] }, 1),
    { issue: 'invalid-screens' });
}

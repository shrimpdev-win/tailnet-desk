'use strict';

const { spawnSync } = require('node:child_process');
const path = require('node:path');

function runProbe(...args) {
  if (process.platform !== 'win32') return { status: 'unsupported' };
  try {
    const system = process.env.PROCESSOR_ARCHITEW6432 ? 'Sysnative' : 'System32';
    const shell = path.join(process.env.SystemRoot, system, 'WindowsPowerShell', 'v1.0', 'powershell.exe');
    const result = spawnSync(shell, [
      '-NoLogo', '-NoProfile', '-NonInteractive', '-File', path.join(__dirname, 'windows.ps1'), ...args,
    ], { encoding: 'utf8', windowsHide: true, timeout: 30000 });
    if (result.status === 0) {
      const snapshot = JSON.parse(result.stdout.trim());
      if (snapshot?.status === 'ok') return snapshot;
    }
  } catch {
    // Never propagate shell diagnostics or local paths.
  }
  return { status: 'unavailable' };
}

function probe() {
  return runProbe();
}

function probeDesktop() {
  return runProbe('-DesktopOnly');
}

const positive = value => Number.isSafeInteger(value) && value > 0;
const version = value => typeof value === 'string' && /^\d+\.\d+\.\d+(\.\d+)?$/.test(value);
const digest = value => typeof value === 'string' && /^[a-f0-9]{64}$/i.test(value);
const list = (values, valid) => Array.isArray(values) && values.length > 0 && Array.from(values).every(valid);

const coordinate = value => Number.isInteger(value) && value >= -2147483648 && value <= 2147483647;

function validScreen(screen) {
  if (!screen || typeof screen !== 'object' || Array.isArray(screen)) return false;
  const { x, y, width, height, dpi, scale } = screen;
  return coordinate(x) && coordinate(y) && positive(width) && positive(height)
    && coordinate(x + width) && coordinate(y + height)
    && positive(dpi) && dpi <= 0xffffffff && positive(scale) && scale === Math.round(dpi * 100 / 96);
}

function desktopProfile(facts, minScreens) {
  if (!positive(minScreens)) return { issue: 'invalid-min-screens' };
  if (facts?.status === 'unsupported') return { issue: 'unsupported-platform' };
  if (facts?.status !== 'ok') return { issue: 'probe-unavailable' };
  if (facts.elevated === true) return { issue: 'elevated' };
  if (facts.elevated !== false) return { issue: 'elevation-unknown' };
  if (facts.interactive !== true || facts.foreground !== true) return { issue: 'desktop-unready' };
  if (facts.inputDown !== false) return { issue: 'input-held-or-unknown' };
  if (!positive(facts.freeMiB)) return { issue: 'memory-unavailable' };
  const { windowsVersion, gpuDrivers } = facts;
  if (!version(windowsVersion) || !list(gpuDrivers, version)) return { issue: 'invalid-versions' };
  if (!list(facts.screens, validScreen)) return { issue: 'invalid-screens' };

  // Project only stable facts and normalize enumeration order without mutating the probe.
  const screens = facts.screens.map(({ x, y, width, height, dpi, scale }) =>
    ({ x, y, width, height, dpi, scale })).sort((a, b) => a.x - b.x || a.y - b.y);
  for (const [i, a] of screens.entries()) {
    for (let j = i + 1; j < screens.length && screens[j].x < a.x + a.width; j++) {
      const b = screens[j];
      if (a.y < b.y + b.height && b.y < a.y + a.height) return { issue: 'overlapping-screens' };
    }
  }
  if (screens.length < minScreens) return { issue: 'insufficient-screens' };
  return { profile: { windowsVersion, gpuDrivers: [...gpuDrivers].sort(), screens } };
}

function evaluate(snapshot, expected) {
  if (snapshot?.status !== 'ok') return ['Windows probe unavailable'];
  const { role, version: target, appSha256, serviceSha256, minScreens = 1,
    scales, freshClipboard = false, minFreeMiB = 1 } = expected ?? {};
  if (!['viewer', 'app', 'service'].includes(role) || !version(target) || !digest(appSha256)
      || ((role === 'service' || serviceSha256 !== undefined) && !digest(serviceSha256))
      || !positive(minScreens) || !positive(minFreeMiB) || typeof freshClipboard !== 'boolean'
      || (scales !== undefined && !list(scales, positive))) {
    return ['Invalid Windows preflight expectations'];
  }

  const issues = [];
  function checkBinary(name, binary, hash) {
    if (binary?.state !== 'running') {
      issues.push(name + ' running identity unavailable');
      return;
    }
    const normalize = value => value.split('.').length === 3 ? value + '.0' : value;
    if (!version(binary.version) || normalize(binary.version) !== normalize(target)) issues.push(name + ' version missing or mismatched');
    if (!digest(binary.sha256) || (hash && binary.sha256.toLowerCase() !== hash.toLowerCase())) {
      issues.push(name + ' SHA256 missing or mismatched');
    }
  }
  checkBinary('App', snapshot.app, appSha256);
  const inactive = ['absent', 'stopped'].includes(snapshot.service?.state);
  if (role === 'app') {
    if (!inactive) issues.push('App receiver requires an inactive service');
  } else if (role === 'service' || !inactive) {
    checkBinary('Service', snapshot.service, serviceSha256);
  }

  if (!version(snapshot.windowsVersion)) issues.push('Windows version unavailable');
  if (!list(snapshot.gpuDrivers, version)) issues.push('GPU driver version unavailable');
  if (snapshot.interactive !== true) issues.push('Interactive desktop unavailable');
  if (snapshot.foreground !== true) issues.push('Foreground window unavailable');
  if (snapshot.inputDown !== false) issues.push('Input held or unknown');
  if (!positive(snapshot.freeMiB) || snapshot.freeMiB < minFreeMiB) issues.push('Available memory unknown or low');
  if (!['empty', 'present'].includes(snapshot.clipboard) || (freshClipboard && snapshot.clipboard !== 'empty')) {
    issues.push('Clipboard unknown or not fresh');
  }

  const screens = snapshot.screens;
  if (!list(screens, s => positive(s?.width) && positive(s.height) && positive(s.dpi)
      && positive(s.scale) && s.scale === Math.round(s.dpi * 100 / 96))) {
    issues.push('Applied monitor geometry or DPI unavailable');
  } else {
    if (screens.length < minScreens) issues.push('Too few screens');
    // Each requested percentage needs its own monitor, independent of enumeration order.
    const available = screens.map(s => s.scale);
    for (const scale of scales ?? []) {
      const index = available.indexOf(scale);
      if (index < 0) {
        issues.push('Required applied monitor scales missing');
        break;
      }
      available.splice(index, 1);
    }
  }
  return issues;
}

module.exports = { probe, probeDesktop, desktopProfile, evaluate };

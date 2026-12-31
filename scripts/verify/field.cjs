'use strict';

const { evaluate } = require('./windows.cjs');
const topologyScenarios = new Set(['S2', 'S6', 'S7']);

const actions = {
  S1: ['viewerPrompt', 'hostPrompt', 'requestAt20sApproveAt42sConnects', 'justBeforeExpiryConnects',
    'justAfterExpiryBlocked', 'expiryNotice', 'refusalNotice', 'refusalBlocked', 'cancelWins',
    'clockChangeCannotExtendOrRevive'],
  S2: ['reconnectRenumberedDisplays', 'splitPhysicalClickTarget', 'splitVirtualClickTarget',
    'detachedPhysicalClickTarget', 'detachedVirtualClickTarget', 'removedDisplayInputDropped',
    'lateOldLayoutIgnored'],
  S3: ['imageBeforeLayout', 'layoutBeforeImage', 'pngToHost', 'pngToViewer', 'largeImageToHost',
    'largeImageToViewer', 'refusedPasteLeavesNoStaleContent', 'sameImageRetryPastesOnce',
    'explorerFileDistinctFromImage'],
  S4: ['concurrentWindowSaveConflict', 'fileLockDetected', 'unlockRetryPreservesOtherChanges',
    'closedWindowLateReplyIgnored', 'accountOwnership', 'sharedOwnership', 'valuesAfterRestart'],
  S5: ['queuedInputBlockedOnViewOnly', 'queuedInputBlockedOnRevocation', 'revokedFramesDropped',
    'lockDropsOldInputAndFrames', 'accountSwitchInvalidatesOldAccess', 'reconnectRechecksAccess',
    'heldKeysReleased', 'heldButtonsReleased'],
  S6: ['parentMovesIndependentlyAcrossDpi', 'secondaryMovesIndependentlyAcrossDpi',
    'actualKakaoTalkSecondaryMovesIndependently', 'f8MovesTarget', 'maximizedStatePreserved',
    'minimumSizeRespected', 'lateReplyHandled', 'undoRestoresPosition', 'elevatedAppRespectsPrivilege',
    'protectedWindowBlocked'],
  S7: ['changeDockingBeforeFirstMove', 'firstDragCrossesRealEdgeWithoutSnap',
    'originalBehaviorAfterRelease', 'originalBehaviorAfterCancel', 'originalBehaviorAfterDisconnect',
    'initiallyDisabledDockingStaysDisabled'],
  S8: ['longSessionUnderRealPressure', 'captureThrottles', 'capturePauses', 'staleQueueSuppressed',
    'pressureReleased', 'latestFrameResumes', 'inputResumes'],
  S9: ['viewerPeerList', 'hostPeerList', 'inboundPolicy', 'outboundPolicy', 'individualTagEnabled',
    'individualTagDisabled', 'overlappingBlockWins', 'rememberedGrantCannotBypassTags',
    'tagCannotBypassDeviceBlock', 'tagCannotBypassApproval', 'viewOnlyEnforced',
    'revocationSurvivesReconnect', 'settingsSurviveRestart'],
  S10: ['freshInstall', 'freshAppLaunch', 'freshServiceLaunch', 'olderViewerCurrentHost',
    'currentViewerOlderHost', 'unsupportedCommandsStayDisabled', 'upgradePublicRelease',
    'upgradeAppRelaunch', 'upgradeServiceRelaunch', 'upgradeSettingsPreserved',
    'interruptInstallation', 'serviceReplacementFailureTriggered', 'rollbackPriorAppRelaunch',
    'rollbackPriorServiceRelaunch', 'rollbackSettingsPreserved'],
};

const preparation = {
  S2: ['physicalAndVirtualDisplays'],
  S3: ['newSession', 'noTextCopyHistory'],
  S6: ['actualKakaoTalkAvailable'],
  S7: ['newSessionBeforeFirstDrag', 'blockSnapEnabled'],
  S8: ['isolatedLoadMachine'],
  S9: ['realTaggedTestPeersAvailable', 'overlapAndRevocationTestReady'],
};

function describeField(scenario, host) {
  const installer = scenario === 'S10';
  if (typeof scenario !== 'string' || !Object.hasOwn(actions, scenario)
      || !(installer ? host === 'shared' : ['app', 'service'].includes(host))) {
    throw new TypeError('Invalid field scenario or host');
  }
  const needsDisplayPair = topologyScenarios.has(scenario);
  const observations = [...actions[scenario]];
  if (scenario === 'S5') {
    observations.push(...(host === 'app' ? ['secureUacControlBlocked']
      : ['secureUacControlBlockedWhenDisabled', 'authorizedUacControlWhenEnabled']));
  }
  return {
    scenario, host,
    schema: {
      candidateId: 'candidate.id', setupSha256: 'measured setup SHA256, lowercase hex',
      runId: 'new lowercase UUID v4', state: 'completed | stopped | tool-error | not-run',
      phases: 'preconditions, observations, cleanup each require one {name, result} per listed name in execution order; result = pass | fail | inconclusive | not-run',
      sequence: 'Check preconditions and before snapshots before testing. Stop on unmet prerequisites. Capture after snapshots at the expected end state before final cleanup. For not-run omit snapshots and all phases.',
      snapshots: installer
        ? 'before and after each contain {fresh, upgrade, rollback} Windows probes. Reset independently. Fresh absent -> candidate, upgrade prior -> candidate, rollback prior -> prior. Both binaries running when installed.'
        : 'before and after each contain {viewer, host} Windows probes. Restore display geometry and service state.'
          + (scenario === 'S3' ? ' Start with both clipboards empty.' : '')
          + (needsDisplayPair
            ? ' Host needs at least two non-overlapping screens with integer x/y and boolean primary, exactly one primary at (0,0).' : '')
          + (['S2', 'S6'].includes(scenario) ? ' Host needs distinct applied monitor scales.' : '')
          + (scenario === 'S7' ? ' Host screens must share an edge of positive length.' : ''),
      ...(needsDisplayPair && {
        remoteDisplayPairSelectable: 'The operator must confirm both host outputs to be tested are individually selectable in the remote display picker. Windows enumeration alone is insufficient. '
          + (scenario === 'S7' ? 'Use a pair sharing the edge to be crossed on the first drag.'
            : scenario === 'S2' ? 'Use one physical and one virtual output with different applied scales.'
              : 'Use a pair with different applied scales.'),
      }),
      ...(installer && { prior: '{version, appSha256, serviceSha256} from verified older public release, lowercase hashes' }),
    },
    preconditions: installer ? ['isolatedInstallerMachine', 'cleanInstallBaseline', 'publicReleaseVerified']
      : ['exclusivePair', 'viewerResponsive', 'hostResponsive', 'activeReceiverVerified',
        'originalSnapBehaviorChecked', ...(needsDisplayPair ? ['remoteDisplayPairSelectable'] : []),
        ...(preparation[scenario] ?? [])],
    observations,
    cleanup: ['allKeysAndButtonsReleased', 'originalEnvironmentRestored'],
  };
}

const digest = value => typeof value === 'string' && /^[a-f0-9]{64}$/.test(value);
const runId = value => typeof value === 'string'
  && /^[a-f0-9]{8}-[a-f0-9]{4}-4[a-f0-9]{3}-[89ab][a-f0-9]{3}-[a-f0-9]{12}$/.test(value);
const binarySet = value => typeof value?.version === 'string' && /^\d+\.\d+\.\d+(\.\d+)?$/.test(value.version)
  && digest(value.appSha256) && digest(value.serviceSha256) && value.appSha256 !== value.serviceSha256;
const validCandidate = value => binarySet(value) && digest(value.id) && digest(value.setupSha256)
  && value.setupSha256 !== value.appSha256 && value.setupSha256 !== value.serviceSha256;

function older(version, target) {
  const left = version.split('.').map(Number);
  const right = target.split('.').map(Number);
  for (let i = 0; i < 4; i++) {
    const delta = (left[i] ?? 0) - (right[i] ?? 0);
    if (delta !== 0) return delta < 0;
  }
  return false;
}

// Windows RECT edges are signed LONGs. Touching edges have no shared pixels.
const coordinate = value => Number.isInteger(value) && value >= -2147483648 && value <= 2147483647;

function placementIssue(screens, requireSharedEdge) {
  const invalid = 'Invalid host monitor placement or primary';
  let primaryCount = 0;
  let sharedEdge = false;
  for (const [i, screen] of screens.entries()) {
    const { x, y, width, height, primary } = screen;
    if (Array.isArray(screen) || !coordinate(x) || !coordinate(y)
        || !coordinate(x + width) || !coordinate(y + height)
        || !coordinate(width) || !coordinate(height) || screen.dpi > 0xffffffff
        || typeof primary !== 'boolean') return invalid;
    if (primary) {
      if (x !== 0 || y !== 0) return invalid;
      primaryCount++;
    }
    for (let j = 0; j < i; j++) {
      const other = screens[j];
      const overlapX = Math.min(x + width, other.x + other.width) - Math.max(x, other.x);
      const overlapY = Math.min(y + height, other.y + other.height) - Math.max(y, other.y);
      if (overlapX > 0 && overlapY > 0) return invalid;
      if ((overlapX === 0 && overlapY > 0) || (overlapY === 0 && overlapX > 0)) sharedEdge = true;
    }
  }
  if (primaryCount !== 1) return invalid;
  if (requireSharedEdge && !sharedEdge) return 'Shared host monitor edge required';
  return null;
}

function inspectSnapshot(snapshot, target, role, scenario, initial) {
  const requirePlacement = role !== 'viewer' && topologyScenarios.has(scenario);
  const issues = evaluate(snapshot, {
    role, version: target.version, appSha256: target.appSha256, serviceSha256: target.serviceSha256,
    freshClipboard: initial && scenario === 'S3',
    minScreens: requirePlacement ? 2 : 1,
  });
  if (!issues.length && requirePlacement) {
    const issue = placementIssue(snapshot.screens, scenario === 'S7');
    if (issue) issues.push(issue);
    if (scenario !== 'S7' && new Set(snapshot.screens.map(screen => screen.scale)).size < 2) {
      issues.push('Mixed host monitor scales required');
    }
  }
  return issues;
}

function machineKeys(scenario) {
  return scenario === 'S10' ? ['fresh', 'upgrade', 'rollback'] : ['viewer', 'host'];
}

// Compare and fingerprint exactly the fields validated for this role.
function profile(snapshot, scenario, key) {
  const includePlacement = key === 'host' && topologyScenarios.has(scenario);
  const screens = snapshot.screens.map(s => {
    const fields = [s.width, s.height, s.dpi, s.scale];
    if (includePlacement) fields.push(s.x, s.y, s.primary);
    return fields.join('/');
  }).sort();
  return JSON.stringify([snapshot.windowsVersion, [...snapshot.gpuDrivers].sort(), screens]);
}

function environment({ scenario, before }) {
  return machineKeys(scenario).map(key => [key, profile(before[key], scenario, key)]);
}

function inspectMachines(candidate, record, issues, initialOnly = false) {
  const { scenario, host, before, after, prior } = record;
  const installer = scenario === 'S10';
  // Both file versions come from the hashed Windows binaries. An older
  // installation cannot have a candidate's executable with a different label.
  if (installer && (!binarySet(prior) || !older(prior.version, candidate.version)
      || [candidate.setupSha256, candidate.appSha256, candidate.serviceSha256]
        .some(hash => hash === prior.appSha256 || hash === prior.serviceSha256))) {
    issues.push('Invalid prior public release');
    return;
  }
  const keys = machineKeys(scenario);
  for (const group of initialOnly ? [before] : [before, after]) {
    if (group && Object.keys(group).some(key => !keys.includes(key))) {
      issues.push('Unexpected field machine');
      return;
    }
  }
  for (const key of keys) {
    const start = before?.[key];
    const end = after?.[key];
    const role = installer ? 'service' : key === 'viewer' ? 'viewer' : host;
    const count = issues.length;
    if (key === 'fresh') {
      // A clean baseline must fail exactly the running-app check and no desktop checks.
      const baseline = inspectSnapshot(start, candidate, 'app', scenario, true);
      if (start?.app?.state !== 'absent' || start.service?.state !== 'absent'
          || baseline.length !== 1 || baseline[0] !== 'App running identity unavailable') {
        issues.push('Fresh installation baseline unavailable');
      }
    } else {
      for (const issue of inspectSnapshot(start, installer ? prior : candidate, role, scenario, true)) {
        issues.push('before.' + key + ': ' + issue);
      }
    }
    if (initialOnly) continue;
    for (const issue of inspectSnapshot(end, key === 'rollback' ? prior : candidate, role, scenario, false)) {
      issues.push('after.' + key + ': ' + issue);
    }
    if (issues.length === count && (profile(start, scenario, key) !== profile(end, scenario, key)
        || (key !== 'fresh' && start.service.state !== end.service.state))) {
      issues.push(key + ' environment changed');
    }
  }
}

function preflight(candidate, record) {
  if (!validCandidate(candidate)) return ['Invalid candidate'];
  const { preconditions } = describeField(record.scenario, record.host);
  const issues = [];
  const rows = Array.isArray(record.preconditions) ? record.preconditions : [];
  if (rows.length !== preconditions.length) issues.push('Incomplete field prerequisites');
  for (const [i, name] of preconditions.entries()) {
    if (rows[i]?.name !== name || rows[i].result !== 'pass') issues.push('Unverified prerequisite: ' + name);
  }
  inspectMachines(candidate, record, issues, true);
  return issues;
}

function evaluateField(candidate, record) {
  const issues = [];
  const result = { status: 'inconclusive', issues, firstMismatch: null };
  if (!validCandidate(candidate)) {
    issues.push('Invalid candidate');
    return result;
  }
  if (record == null) return { ...result, status: 'not-run' };
  const { scenario, host, state } = record;
  let task;
  try {
    task = describeField(scenario, host);
  } catch {
    issues.push('Invalid field scenario or host');
    return result;
  }
  Object.assign(result, { scenario, host });
  if (digest(record.candidateId)) result.candidateId = record.candidateId;
  if (digest(record.setupSha256)) result.setupSha256 = record.setupSha256;
  if (runId(record.runId)) result.runId = record.runId;
  if (!result.runId || result.candidateId !== candidate.id || result.setupSha256 !== candidate.setupSha256) {
    issues.push('Invalid run or candidate identity');
    return result;
  }
  if (state === 'not-run') {
    if (['before', 'after', 'preconditions', 'observations', 'cleanup'].some(key => Object.hasOwn(record, key))) {
      issues.push('Unexpected evidence for unstarted session');
    } else result.status = 'not-run';
    return result;
  }
  if (state !== 'completed') issues.push(state === 'stopped' ? 'Session stopped' : 'Session unavailable or incomplete');
  inspectMachines(candidate, record, issues);
  for (const phase of ['preconditions', 'observations', 'cleanup']) {
    const pending = new Set(task[phase]);
    const rows = record[phase];
    if (!Array.isArray(rows)) {
      issues.push(phase + ' missing');
      continue;
    }
    for (const [index, row] of rows.entries()) {
      if (row?.name !== task[phase][index] || !pending.delete(row?.name)) {
        issues.push(phase + ' unknown or duplicate item');
        break;
      }
      if (row.result === 'pass') continue;
      if (phase === 'observations' && row.result === 'fail') {
        result.firstMismatch ??= row.name;
      } else {
        issues.push(phase + ' unverified: ' + row.name);
      }
    }
    if (pending.size) issues.push(phase + ' missing: ' + pending.values().next().value);
  }
  if (!issues.length) result.status = result.firstMismatch ? 'fail' : 'pass';
  if (result.firstMismatch) issues.push('Observation failed: ' + result.firstMismatch);
  return result;
}

module.exports = { describeField, evaluateField, preflight, environment };

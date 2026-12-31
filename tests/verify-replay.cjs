'use strict';

const assert = require('node:assert/strict');
const { protocols, describe, replay } = require('../scripts/verify/replay.cjs');

// Hand-authored evidence, independent of the protocol table.
function trace(...events) {
  return events.map((event, seq) => ({ atMs: 100 + Math.floor(seq / 2), seq, event }));
}

function prompt(time, ...events) {
  return trace('disconnected', 'fresh-request', ...events).map((record, index) =>
    ({ ...record, atMs: 800 + ([0, 20_000][index] ?? time) }));
}

const retry = trace('no-text-history', 'layout-ack', 'first-image', 'image-refused',
  'paste', 'paste-blocked', 'retry-same-image', 'image-ready', 'paste', 'image-pasted');
const secure = ['control-session', 'uac-policy-enabled', 'secure-desktop'];

for (const host of ['app', 'service']) {
  function check(name, observations, status = 'pass', reason, index) {
    const result = replay(name, host, observations);
    assert.equal(result.status, status, name);
    assert.equal(result.windows, 'not-run');
    if (reason) {
      assert.equal(result.firstDivergence.reason, reason);
      assert.equal(result.firstDivergence.index, index);
    } else {
      assert.equal(result.firstDivergence, null);
    }
    return result.firstDivergence;
  }

  check('s1-recovery', prompt(42_000, 'approve', 'accepted'));
  check('s1-deny', prompt(42_000, 'deny', 'denied'));
  check('s1-before-expiry', prompt(49_999, 'approve', 'accepted'));
  check('s1-before-expiry', prompt(49_999, 'approve', 'accepted')
    .with(3, { atMs: 50_800, seq: 3, event: 'accepted' }), 'fail', 'late-approval', 3);
  check('s1-clock-invalidated', prompt(42_000, 'wall-clock-before-verification', 'expired', 'approve', 'no-reply')
    .with(2, { atMs: 40_800, seq: 2, event: 'wall-clock-before-verification' })
    .with(3, { atMs: 40_800, seq: 3, event: 'expired' }));
  check('s1-at-expiry', prompt(50_000, 'approve', 'expired'));
  check('s1-after-expiry', prompt(50_001, 'approve', 'expired'));
  check('s1-at-expiry', prompt(50_000, 'approve', 'accepted'), 'fail', 'event', 3);
  check('s1-before-expiry', prompt(50_000, 'approve', 'accepted'), 'inconclusive', 'time', 2);
  check('s1-cancel-first', prompt(42_000, 'cancel', 'approve', 'no-reply'));
  check('s1-cancel-first', prompt(42_000, 'cancel', 'approve', 'accepted'), 'fail', 'event', 4);
  check('s1-reply-first', prompt(42_000, 'approve', 'accepted', 'cancel'));
  check('s1-short-ttl', prompt(42_000, 'approve', 'expired')
    .with(1, { atMs: 20_800, seq: 1, event: 'request-ttl-22s' }));
  check('s1-clock-rollback', prompt(50_001, 'wall-clock-back', 'approve', 'expired')
    .with(2, { atMs: 40_800, seq: 2, event: 'wall-clock-back' }));

  const removed = ['reconnect', 'displays-renumbered', 'layout-requested', 'target-removed',
    'stale-layout-ack', 'ack-ignored', 'old-target-input'];
  check('s2-removed', trace(...removed, 'input-blocked'));
  check('s2-removed', trace(...removed, 'wrong-display'), 'fail', 'event', 7);
  check('s2-removed', trace(...removed.slice(0, 5), 'ack-applied'), 'fail', 'event', 5);
  check('s2-renumbered', trace('reconnect', 'displays-renumbered', 'layout-requested',
    'stale-layout-ack', 'ack-ignored', 'current-layout-ack', 'target-input', 'same-display'));

  check('s3-retry', retry);
  check('s3-queued-until-ack', trace('no-text-history', 'first-image', 'layout-ack',
    'image-ready', 'paste', 'image-pasted'));
  check('s3-refused-before-ack', trace('no-text-history', 'first-image', 'image-refused', 'layout-ack',
    'paste', 'paste-blocked', 'retry-same-image', 'image-ready', 'paste', 'image-pasted'));
  check('s3-delayed', trace('no-text-history', 'layout-ack', 'first-image', 'paste',
    'paste-blocked', 'image-ready', 'paste', 'image-pasted'));
  check('s3-image-first', trace('no-text-history', 'first-image', 'layout-ack', 'image-refused',
    'paste', 'paste-blocked', 'retry-same-image', 'image-ready', 'paste', 'image-pasted'));
  const wrong = structuredClone(retry);
  wrong[5].event = 'prior-pasted';
  wrong[9].event = 'prior-pasted';
  assert.deepEqual(check('s3-retry', wrong, 'fail', 'event', 5), {
    index: 5, reason: 'event', relativeMs: 2, expected: 'paste-blocked', actual: 'prior-pasted',
  });
  check('s3-retry', retry.slice(0, -1), 'fail', 'missing', 9);
  check('s3-retry', retry.toSpliced(3, 1), 'fail', 'missing', 3);
  check('s3-retry', [...retry, { atMs: 105, seq: 0, event: 'image-pasted' }], 'fail', 'extra', 10);
  check('s3-retry', trace('no-text-history', 'layout-ack', 'layout-ack', 'first-image'),
    'fail', 'extra', 2);

  const conflict = ['two-editors', 'first-save-committed', 'stale-save'];
  check('s4-conflict', trace(...conflict, 'revision-conflict', 'first-change-preserved'));
  check('s4-conflict', trace(...conflict, 'file-busy'), 'fail', 'event', 3);
  check('s4-busy', trace('first-save-committed', 'file-locked', 'current-save', 'file-busy',
    'file-unlocked', 'retry-current-save', 'both-changes-preserved'));
  check('s4-closed', trace('save-pending', 'editor-closed', 'late-save-failure', 'newer-settings-preserved'));
  check('s4-closed-success', trace('save-pending', 'editor-closed', 'newer-save-committed',
    'late-save-success', 'newer-settings-preserved'));

  const late = ['input-queued', 'authority-revoked', 'dispatch'];
  check('s5-revoked', trace(...late, 'input-blocked', 'reconnect', 'old-authority-input', 'input-blocked'));
  check('s5-revoked', trace(...late, 'input-started'), 'fail', 'event', 3);
  check('s5-view-only', trace('input-queued', 'view-only', 'dispatch', 'input-blocked'));
  check('s5-lock', trace('frame-queued', 'desktop-locked', 'dispatch-old-frame', 'frame-blocked'));
  check('s5-dispatched-first', trace('input-queued', 'dispatch', 'input-started',
    'authority-revoked', 'old-authority-input', 'input-blocked'));
  check('s5-secure', trace(...secure, host === 'service' ? 'uac-authorized' : 'uac-denied'));
  check('s5-secure', trace(...secure, host === 'service' ? 'uac-denied' : 'uac-authorized'),
    'fail', 'event', 3);
  check('s5-secure-view-only', trace(...secure, 'view-only', 'uac-denied'));
  check('s5-secure-disabled', trace(...secure, 'uac-policy-disabled', 'uac-denied'));

  check('s3-retry', [], 'not-run');
  check('s3-retry', null, 'inconclusive', 'invalid-trace', null);
  for (const patch of [{ seq: 0 }, { atMs: 99 }]) {
    check('s3-retry', retry.with(1, { ...retry[1], ...patch }), 'inconclusive', 'order', 1);
  }
  for (const patch of [{ seq: -1 }, { seq: 1.5 }, { atMs: NaN }, { atMs: Infinity },
    { atMs: '100' }, { event: 'private-value' }, { extra: 'private-value' }]) {
    const error = check('s3-retry', retry.with(1, { ...retry[1], ...patch }),
      'inconclusive', 'invalid-record', 1);
    assert.equal(error.actual, null);
    assert.doesNotMatch(JSON.stringify(error), /private-value/);
  }
  check('s3-retry', Array(1), 'inconclusive', 'invalid-record', 0);
}

assert.equal(protocols['s3-retry'].scenario, 'S3');
assert.equal(describe('s1-at-expiry', 'app').steps[2].relativeMs, 50_000);
assert.throws(() => describe('constructor', 'app'), RangeError);
assert.throws(() => replay('s3-retry', 'viewer', retry), RangeError);
assert.throws(() => replay('private-value', 'app', []), /^RangeError: Unknown replay protocol$/);

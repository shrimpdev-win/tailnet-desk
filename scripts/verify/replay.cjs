'use strict';

// Only scheduled synthetic inputs constrain elapsed time. Decisions have no latency target.
const input = (event, relativeMs = null) => Object.freeze({ kind: 'input', event, relativeMs });
const decision = event => Object.freeze({ kind: 'decision', event, relativeMs: null });

function protocol(scenario, ...steps) {
  const forHost = host => Object.freeze(steps.map(step => step[host] ?? step));
  return Object.freeze({ scenario, app: forHost('app'), service: forHost('service') });
}

// Both hosts exercise these boundaries in fresh_approval_during_recovery_uses_its_own_deadline.
function approval(at, outcome, action = 'approve', request = 'fresh-request') {
  return protocol('S1', input('disconnected', 0), input(request, 20_000),
    input(action, at), decision(outcome));
}

const recovery = [input('disconnected', 0), input('fresh-request', 20_000)];
const retry = [decision('image-refused'), input('paste'), decision('paste-blocked'),
  input('retry-same-image'), decision('image-ready'), input('paste'), decision('image-pasted')];
const remap = [input('reconnect'), input('displays-renumbered'), input('layout-requested')];
const secure = [input('control-session'), input('uac-policy-enabled'), input('secure-desktop')];

const protocols = Object.freeze({
  's1-recovery': approval(42_000, 'accepted'),
  's1-deny': approval(42_000, 'denied', 'deny'),
  's1-before-expiry': approval(49_999, 'accepted'),
  's1-at-expiry': approval(50_000, 'expired'),
  's1-after-expiry': approval(50_001, 'expired'),
  's1-short-ttl': approval(42_000, 'expired', 'approve', 'request-ttl-22s'),
  's1-cancel-first': protocol('S1', ...recovery,
    input('cancel', 42_000), input('approve'), decision('no-reply')),
  's1-reply-first': protocol('S1', ...recovery,
    input('approve', 42_000), decision('accepted'), input('cancel')),
  's1-clock-rollback': protocol('S1', ...recovery,
    input('wall-clock-back', 40_000), input('approve', 50_001), decision('expired')),
  's1-clock-invalidated': protocol('S1', ...recovery, input('wall-clock-before-verification', 40_000),
    decision('expired'), input('approve', 42_000), decision('no-reply')),

  's2-removed': protocol('S2', ...remap, input('target-removed'), input('stale-layout-ack'),
    decision('ack-ignored'), input('old-target-input'), decision('input-blocked')),
  's2-renumbered': protocol('S2', ...remap, input('stale-layout-ack'), decision('ack-ignored'),
    input('current-layout-ack'), input('target-input'), decision('same-display')),

  's3-retry': protocol('S3', input('no-text-history'), input('layout-ack'),
    input('first-image'), ...retry),
  's3-image-first': protocol('S3', input('no-text-history'), input('first-image'),
    input('layout-ack'), ...retry),
  's3-refused-before-ack': protocol('S3', input('no-text-history'), input('first-image'),
    decision('image-refused'), input('layout-ack'), ...retry.slice(1)),
  's3-queued-until-ack': protocol('S3', input('no-text-history'), input('first-image'),
    input('layout-ack'), decision('image-ready'), input('paste'), decision('image-pasted')),
  's3-delayed': protocol('S3', input('no-text-history'), input('layout-ack'),
    input('first-image'), input('paste'), decision('paste-blocked'),
    decision('image-ready'), input('paste'), decision('image-pasted')),

  's4-conflict': protocol('S4', input('two-editors'), input('first-save-committed'),
    input('stale-save'), decision('revision-conflict'), decision('first-change-preserved')),
  's4-busy': protocol('S4', input('first-save-committed'), input('file-locked'),
    input('current-save'), decision('file-busy'), input('file-unlocked'),
    input('retry-current-save'), decision('both-changes-preserved')),
  's4-closed': protocol('S4', input('save-pending'), input('editor-closed'),
    input('late-save-failure'), decision('newer-settings-preserved')),
  's4-closed-success': protocol('S4', input('save-pending'), input('editor-closed'),
    input('newer-save-committed'), input('late-save-success'), decision('newer-settings-preserved')),

  's5-revoked': protocol('S5', input('input-queued'), input('authority-revoked'),
    input('dispatch'), decision('input-blocked'), input('reconnect'),
    input('old-authority-input'), decision('input-blocked')),
  's5-view-only': protocol('S5', input('input-queued'), input('view-only'),
    input('dispatch'), decision('input-blocked')),
  's5-lock': protocol('S5', input('frame-queued'), input('desktop-locked'),
    input('dispatch-old-frame'), decision('frame-blocked')),
  's5-dispatched-first': protocol('S5', input('input-queued'), input('dispatch'),
    decision('input-started'), input('authority-revoked'), input('old-authority-input'),
    decision('input-blocked')),
  // Ordinary app vs SYSTEM service. Authorization only, not successful injection.
  's5-secure': protocol('S5', ...secure, {
    app: decision('uac-denied'), service: decision('uac-authorized'),
  }),
  's5-secure-view-only': protocol('S5', ...secure, input('view-only'), decision('uac-denied')),
  's5-secure-disabled': protocol('S5', ...secure, input('uac-policy-disabled'), decision('uac-denied')),
});

const vocabulary = new Set(['prior-pasted', 'wrong-display', 'ack-applied',
  'settings-overwritten', 'frame-started']);
for (const { app, service } of Object.values(protocols)) {
  for (const step of [...app, ...service]) vocabulary.add(step.event);
}

function describe(name, host) {
  if (typeof name !== 'string' || !Object.hasOwn(protocols, name)) {
    throw new RangeError('Unknown replay protocol');
  }
  if (host !== 'app' && host !== 'service') throw new RangeError('Unknown replay host');
  const protocol = protocols[name];
  return { name, host, scenario: protocol.scenario, steps: protocol[host] };
}

function valid(record) {
  if (!record || typeof record !== 'object' || Array.isArray(record)) return false;
  return Reflect.ownKeys(record).length === 3 &&
    ['atMs', 'seq', 'event'].every(key => Object.getOwnPropertyDescriptor(record, key)?.value !== undefined) &&
    Number.isSafeInteger(record.atMs) && record.atMs >= 0 &&
    Number.isSafeInteger(record.seq) && record.seq >= 0 && vocabulary.has(record.event);
}

function replay(name, host, observations) {
  const { scenario, steps } = describe(name, host);
  const report = (status, firstDivergence = null) =>
    ({ name, host, scenario, status, firstDivergence, windows: 'not-run' });
  if (!Array.isArray(observations)) return report('inconclusive', {
    index: null, reason: 'invalid-trace', relativeMs: null, expected: null, actual: null,
  });
  if (!observations.length) return report('not-run');

  // Never sort away an inversion or print an unrecognized record.
  for (let index = 0; index < Math.max(steps.length, observations.length); index++) {
    const step = steps[index];
    const expected = step?.event ?? null;
    const mismatch = (reason, relativeMs, actual, status = 'fail') =>
      report(status, { index, reason, relativeMs, expected, actual });
    if (index === observations.length) {
      return mismatch('missing', step.relativeMs ?? null, null);
    }
    const record = observations[index];
    if (!valid(record)) return mismatch('invalid-record', null, null, 'inconclusive');
    const { atMs, seq, event } = record;
    const relativeMs = atMs - observations[0].atMs;
    const previous = observations[index - 1];
    if (previous && (atMs < previous.atMs || (atMs === previous.atMs && seq <= previous.seq))) {
      return mismatch('order', relativeMs, event, 'inconclusive');
    }
    if (!step) return mismatch('extra', relativeMs, event);
    if (event !== expected) {
      const next = observations[index + 1];
      if (valid(next) && next.event === expected) return mismatch('extra', relativeMs, event);
      if (steps[index + 1]?.event === event) return mismatch('missing', relativeMs, event);
      return mismatch('event', relativeMs, event);
    }
    // The decision timestamp is the host's commit point, not network delivery.
    if (scenario === 'S1' && event === 'accepted' && relativeMs >= 50_000) {
      return mismatch('late-approval', relativeMs, event);
    }
    if (step.relativeMs !== null && relativeMs !== step.relativeMs) {
      return mismatch('time', relativeMs, event, 'inconclusive');
    }
  }
  return report('pass');
}

module.exports = { protocols, describe, replay };

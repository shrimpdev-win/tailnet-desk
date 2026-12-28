'use strict';
const { test } = require('node:test');
const assert = require('node:assert/strict');
const { deflateSync } = require('node:zlib');
const {
  decodeRects, parseFrame, bgraToRgba, bgraToRgbaInPlace,
  CODEC, VideoCodecSink, MAX_DECODE_QUEUE, HEVC_ACCEL, hevcCodecsFor, probeHevc,
} = require('../ui/scripts/frame-decoder.js');

const pixel = (x, dataOffset, dataLen) => ({ x, y: 0, width: 1, height: 1, dataOffset, dataLen });
test('Raw rects may share an unaligned slice without changing the source', async () => {
  const payload = Uint8Array.of(0, 11, 22, 33, 44);
  const rects = [pixel(0, 1, 4), pixel(1, 1, 4)];
  const decoded = await decodeRects({ codec: CODEC.RAW, rects, payload });
  for (const item of decoded) assert.deepEqual(item.rgba, Uint8ClampedArray.of(33, 22, 11, 255));
  assert.deepEqual(bgraToRgba(payload.subarray(1)), decoded[0].rgba);
  assert.deepEqual([...payload], [0, 11, 22, 33, 44]);
});

test('Independent zlib streams keep paint order and fail the whole frame on bad output', async () => {
  const chunks = [], rects = [];
  let size = 0;
  for (let i = 0; i < 19; i++) {
    const chunk = deflateSync(Uint8Array.of(i, 250, i + 80, i * 10));
    chunks.push(chunk);
    rects.push(pixel(18 - i, size, chunk.length));
    size += chunk.length;
  }
  const frame = { codec: CODEC.ZLIB, rects, payload: Buffer.concat(chunks) };
  const result = await decodeRects(frame);
  assert.equal(result.length, rects.length);
  result.forEach(({ x, rgba }, i) => {
    assert.equal(x, 18 - i);
    assert.deepEqual(rgba, Uint8ClampedArray.of(i + 80, 250, i, 255));
  });
  rects[17].width = 2;
  await assert.rejects(decodeRects(frame), /length mismatch/);
  rects[17].width = 1;
  rects[17].dataLen--;
  await assert.rejects(decodeRects(frame));
});

test('bgraToRgbaInPlace converts aligned and unaligned buffers without copying', async () => {
  // 4-byte aligned buffer (2 pixels: BGRA -> RGBA with forced alpha=255)
  const aligned = Uint8Array.of(10, 20, 30, 0, 40, 50, 60, 128);
  const outAligned = bgraToRgbaInPlace(aligned);
  assert.equal(outAligned.buffer, aligned.buffer);
  assert.equal(outAligned.byteOffset, aligned.byteOffset);
  assert.deepEqual(outAligned, Uint8ClampedArray.of(30, 20, 10, 255, 60, 50, 40, 255));

  // Unaligned subarray(1): guard prefix/suffix bytes stay intact
  const backing = Uint8Array.of(99, 1, 2, 3, 4, 88);
  const sub = backing.subarray(1, 5);
  const outUnaligned = bgraToRgbaInPlace(sub);
  assert.equal(outUnaligned.buffer, backing.buffer);
  assert.equal(outUnaligned.byteOffset, 1);
  assert.deepEqual(outUnaligned, Uint8ClampedArray.of(3, 2, 1, 255));
  assert.equal(backing[0], 99);
  assert.equal(backing[5], 88);

  // Owned RAW frame with disjoint rects avoids copying payload
  const disjointPayload = Uint8Array.of(0, 0, 11, 22, 33, 44, 55, 66, 77, 88);
  const disjointRects = [pixel(0, 2, 4), pixel(1, 6, 4)];
  const decodedInPlace = await decodeRects({ codec: CODEC.RAW, rects: disjointRects, payload: disjointPayload }, { inPlace: true });
  assert.equal(decodedInPlace[0].rgba.buffer, disjointPayload.buffer);
  assert.equal(decodedInPlace[1].rgba.buffer, disjointPayload.buffer);
  assert.deepEqual(decodedInPlace[0].rgba, Uint8ClampedArray.of(33, 22, 11, 255));
  assert.deepEqual(decodedInPlace[1].rgba, Uint8ClampedArray.of(77, 66, 55, 255));

  // Even with inPlace:true, overlapping RAW rects must fall back to copying to avoid double-swapping
  const sharedPayload = Uint8Array.of(0, 11, 22, 33, 44);
  const overlapRects = [pixel(0, 1, 4), pixel(1, 1, 4)];
  const decodedOverlap = await decodeRects({ codec: CODEC.RAW, rects: overlapRects, payload: sharedPayload }, { inPlace: true });
  assert.notEqual(decodedOverlap[0].rgba.buffer, sharedPayload.buffer);
  assert.deepEqual(decodedOverlap[0].rgba, Uint8ClampedArray.of(33, 22, 11, 255));
  assert.deepEqual(decodedOverlap[1].rgba, Uint8ClampedArray.of(33, 22, 11, 255));
  assert.deepEqual([...sharedPayload], [0, 11, 22, 33, 44]);
});

function tileFrame(width, height, rects, codec = CODEC.ZLIB) {
  const sizes = rects.map(([, , w, h]) => codec === CODEC.RAW ? w * h * 4 : 1);
  const buf = new ArrayBuffer(34 + rects.length * 24 + sizes.reduce((a, b) => a + b, 0));
  const dv = new DataView(buf);
  dv.setUint32(12, width);
  dv.setUint32(16, height);
  dv.setUint8(28, codec);
  dv.setUint8(29, 1);
  dv.setUint32(30, rects.length);
  let offset = 0;
  rects.forEach((rect, i) => {
    [...rect, offset, sizes[i]].forEach((v, k) => dv.setUint32(34 + i * 24 + k * 4, v));
    offset += sizes[i];
  });
  return buf;
}

test('parseFrame rejects tile rects that add up to more than the canvas', () => {
  const full = [0, 0, 3840, 2160];
  assert.equal(parseFrame(tileFrame(3840, 2160, [full])).rects.length, 1);
  const tiles = [];
  for (let y = 0; y < 2160; y += 432) for (let x = 0; x < 3840; x += 480) tiles.push([x, y, 480, 432]);
  assert.equal(parseFrame(tileFrame(3840, 2160, tiles)).rects.length, 40);
  assert.throws(() => parseFrame(tileFrame(3840, 2160, [full, full])), /rect area exceeds canvas/);
  assert.throws(() => parseFrame(tileFrame(3840, 2160, [...tiles, [0, 0, 1, 1]])), /rect area exceeds canvas/);
  assert.throws(() => parseFrame(tileFrame(2, 2, [[0, 0, 2, 2], [0, 0, 1, 1]], CODEC.RAW)), /rect area exceeds canvas/);
});

test('VideoCodecSink backs off exponentially on repeated errors and resets after sustained output', (t) => {
  let now = 1000;
  const decoders = [];
  const saved = { VideoDecoder: globalThis.VideoDecoder, EncodedVideoChunk: globalThis.EncodedVideoChunk };
  t.mock.method(globalThis.performance, 'now', () => now);
  globalThis.VideoDecoder = class {
    constructor(init) { this.init = init; this.state = 'unconfigured'; this.decodeQueueSize = 0; decoders.push(this); }
    configure() { this.state = 'configured'; }
    decode() {}
    close() { this.state = 'closed'; }
  };
  globalThis.EncodedVideoChunk = class {};
  t.after(() => Object.assign(globalThis, saved));

  t.mock.timers.enable({ apis: ['setTimeout'] });
  const delays = [];
  let reported = 0;
  const sink = new VideoCodecSink(() => {}, () => { reported++; });
  const error = () => {
    decoders.at(-1).init.error(new Error('decode'));
    delays.push(sink.holdUntil - now);
  };
  const key = { width: 1280, height: 720, isKeyframe: true, payload: Uint8Array.of(1) };
  const fail = () => {
    assert.equal(sink.feed(key), true);
    const before = reported;
    error();
    const delay = delays.at(-1);
    assert.equal(reported, before + (delay ? 0 : 1), 'the keyframe callback is deferred while backing off');
    if (delay) {
      const count = decoders.length;
      now += delay - 1;
      assert.equal(sink.feed(key), false, 'no decoder while backing off');
      assert.equal(decoders.length, count);
      now += 1;
      t.mock.timers.tick(delay);
      assert.equal(reported, before + 1);
    }
  };
  for (let i = 0; i < 11; i++) fail();
  // 1st error and both decoder preference switches (2nd, 4th) retry at once.
  assert.deepEqual(delays, [0, 0, 200, 0, 400, 800, 1600, 3200, 5000, 5000, 5000]);

  const output = () => decoders.at(-1).init.output({ close() {} });
  assert.equal(sink.feed(key), true);
  output();
  error();
  assert.equal(delays.at(-1), 5000, 'a single output does not clear the history');
  now += 5000;

  assert.equal(sink.feed(key), true);
  for (let i = 0; i < 30; i++) output();
  error();
  assert.equal(delays.at(-1), 0, 'sustained output resets the backoff');
  sink.close();
});

function videoFrameBuf(codec, width, height, isKeyframe, payload) {
  const buf = new ArrayBuffer(34 + payload.length);
  const dv = new DataView(buf);
  dv.setBigUint64(0, 7n);
  dv.setUint32(8, 2);
  dv.setUint32(12, width);
  dv.setUint32(16, height);
  dv.setBigUint64(20, 1234n);
  dv.setUint8(28, codec);
  dv.setUint8(29, isKeyframe ? 1 : 0);
  dv.setUint32(30, 0);
  new Uint8Array(buf, 34).set(payload);
  return buf;
}

test('parseFrame supports CODEC.HEVC = 4 while preserving RAW/ZLIB/H264 and rejecting invalid codecs', () => {
  assert.equal(CODEC.RAW, 1);
  assert.equal(CODEC.ZLIB, 2);
  assert.equal(CODEC.H264, 3);
  assert.equal(CODEC.HEVC, 4);

  const hevcAnnexB = Uint8Array.of(0, 0, 0, 1, 0x40, 0x01, 0, 0, 0, 1, 0x26, 0x01);
  const parsed = parseFrame(videoFrameBuf(CODEC.HEVC, 3840, 2160, true, hevcAnnexB));
  assert.equal(parsed.codec, CODEC.HEVC);
  assert.equal(parsed.monitorId, 2);
  assert.equal(parsed.width, 3840);
  assert.equal(parsed.height, 2160);
  assert.equal(parsed.isKeyframe, true);
  assert.equal(parsed.rects.length, 0);
  assert.deepEqual([...parsed.payload], [...hevcAnnexB]);

  const h264Parsed = parseFrame(videoFrameBuf(CODEC.H264, 1920, 1080, false, Uint8Array.of(0, 0, 0, 1, 0x41)));
  assert.equal(h264Parsed.codec, CODEC.H264);
  assert.equal(h264Parsed.isKeyframe, false);

  assert.throws(() => parseFrame(videoFrameBuf(0, 1920, 1080, true, Uint8Array.of(1))), /unknown codec/);
  assert.throws(() => parseFrame(videoFrameBuf(5, 1920, 1080, true, Uint8Array.of(1))), /unknown codec/);
});

test('probeHevc probes Annex-B hev1/hvc1 hardware-only without description or software fallback', async (t) => {
  const saved = { VideoDecoder: globalThis.VideoDecoder };
  const calls = [];
  globalThis.VideoDecoder = class {
    static async isConfigSupported(cfg) {
      calls.push(cfg);
      return { supported: cfg.codec === 'hvc1.1.6.L120.B0' && cfg.hardwareAcceleration === 'prefer-hardware' };
    }
  };
  t.after(() => Object.assign(globalThis, saved));

  assert.deepEqual(HEVC_ACCEL, ['prefer-hardware']);
  assert.deepEqual(hevcCodecsFor(1920, 1080), ['hev1.1.6.L120.90', 'hvc1.1.6.L120.B0']);
  const matched = await probeHevc(1920, 1080);
  assert.equal(matched, 'hvc1.1.6.L120.B0');
  assert.equal(calls.length, 2);
  assert.deepEqual(calls.map(c => c.codec), ['hev1.1.6.L120.90', 'hvc1.1.6.L120.B0']);
  assert.ok(calls.every(c => c.hardwareAcceleration === 'prefer-hardware'));
  assert.ok(calls.every(c => !('description' in c)));
});

function hevcHarness(t) {
  const saved = { VideoDecoder: globalThis.VideoDecoder, EncodedVideoChunk: globalThis.EncodedVideoChunk };
  const configs = [], decoders = [], errors = [], fallbacks = [], frames = [];
  const behavior = { configure: 'ok', throwDecode: false };
  globalThis.VideoDecoder = class {
    constructor(init) { this.init = init; this.state = 'unconfigured'; this.decodeQueueSize = 0; decoders.push(this); }
    configure(cfg) {
      configs.push(cfg);
      if (behavior.configure === 'throw') throw new Error('HW HEVC rejected');
      if (behavior.configure === 'unconfigured') return;
      this.state = 'configured';
    }
    decode() { if (behavior.throwDecode) throw new Error('decode threw'); }
    close() { this.state = 'closed'; }
  };
  globalThis.EncodedVideoChunk = class { constructor(init) { Object.assign(this, init); } };
  t.after(() => Object.assign(globalThis, saved));
  const sink = new VideoCodecSink(frame => frames.push(frame), error => errors.push(error), {
    coalesce: false,
    onCodecFallback: (info) => fallbacks.push(info),
  });
  const hevcKey = { codec: CODEC.HEVC, width: 1920, height: 1080, isKeyframe: true, payload: Uint8Array.of(0, 0, 0, 1, 0x26) };
  t.after(() => sink.close());
  return { sink, hevcKey, configs, decoders, errors, fallbacks, frames, behavior };
}

test('HEVC runtime errors request IDRs, ignore stale callbacks and reset after five valid outputs', (t) => {
  const { sink, hevcKey, configs, decoders, errors, fallbacks, frames, behavior } = hevcHarness(t);
  assert.equal(sink.feed(hevcKey), true);
  assert.equal(sink.activeCodecString, 'hev1.1.6.L120.90');
  assert.equal(sink.activeAccel, 'prefer-hardware');
  assert.ok(!('description' in configs.at(-1)));

  const first = decoders.at(-1);
  first.init.error(new Error('lost reference'));
  assert.equal(first.state, 'closed');
  assert.equal(sink.waitKey, true);
  assert.equal(sink.hevcDecodeErrors, 1);
  assert.equal(sink.feed({ ...hevcKey, isKeyframe: false }), false);
  assert.equal(decoders.length, 1, 'wait for a fresh IDR before reopening the decoder');
  assert.equal(errors.length, 1);
  assert.equal(fallbacks.length, 0);
  behavior.throwDecode = true;
  assert.equal(sink.feed(hevcKey), false);
  assert.equal(sink.hevcDecodeErrors, 2);
  assert.equal(errors.length, 2);
  assert.equal(sink.hevcFailed, false);
  assert.equal(sink.waitKey, true);
  assert.equal(sink.held(), false);
  behavior.throwDecode = false;
  assert.equal(sink.feed(hevcKey), true);
  first.init.error(new Error('late callback'));
  let closed = 0;
  first.init.output({ close() { closed++; } });
  assert.equal(closed, 1);
  assert.equal(frames.length, 0);
  assert.equal(sink.hevcDecodeErrors, 2);
  const delta = { ...hevcKey, isKeyframe: false };
  const recover = (failures) => {
    for (let n = 1; n <= 5; n++) {
      if (n > 1) assert.equal(sink.feed(delta), true);
      decoders.at(-1).init.output({ close() { closed++; } });
      assert.equal(sink.hevcDecodeErrors, n < 5 ? failures : 0);
    }
  };
  recover(2);
  assert.equal(frames.length, 5);
  assert.equal(closed, 6);
  assert.equal(sink.feed(delta), true);
  decoders.at(-1).init.error(new Error('bad delta'));
  assert.equal(sink.hevcDecodeErrors, 1);
  assert.equal(errors.length, 3);
  assert.equal(sink.feed(hevcKey), true);
  recover(1);
  assert.equal(fallbacks.length, 0);
  assert.ok(configs.every(c => c.hardwareAcceleration === 'prefer-hardware'));
});

for (const good of [1, 4]) test(`HEVC falls back after three bad deltas separated by ${good} good frame(s)`, (t) => {
  const { sink, hevcKey, decoders, errors, fallbacks } = hevcHarness(t);
  const delta = { ...hevcKey, isKeyframe: false };
  for (let attempt = 1; attempt <= 3; attempt++) {
    for (let n = 0; n < good; n++) {
      assert.equal(sink.feed(n === 0 ? hevcKey : delta), true);
      decoders.at(-1).init.output({ close() {} });
    }
    assert.equal(sink.feed(delta), true);
    decoders.at(-1).init.error(new Error('bad delta'));
    assert.equal(sink.hevcDecodeErrors, attempt);
    assert.equal(errors.length, Math.min(attempt, 2));
    assert.equal(sink.hevcFailed, attempt === 3);
  }
  assert.deepEqual(fallbacks.map(f => f.reason), ['decode_error']);
  assert.equal(sink.feed(hevcKey), false);
});

for (const kind of ['decode_error', 'decode_throw']) test('HEVC ' + kind + ' falls back on the third consecutive failure and permits manual retry', (t) => {
  const { sink, hevcKey, configs, decoders, errors, fallbacks, behavior } = hevcHarness(t);
  behavior.throwDecode = kind === 'decode_throw';
  for (let failure = 1; failure <= 3; failure++) {
    assert.equal(sink.feed(hevcKey), !behavior.throwDecode);
    if (!behavior.throwDecode) decoders.at(-1).init.error(new Error('HEVC hardware error'));
    assert.equal(decoders.at(-1).state, 'closed');
    assert.equal(sink.waitKey, true);
    assert.equal(sink.hevcFailed, failure === 3);
    assert.equal(errors.length, Math.min(failure, 2));
    assert.equal(fallbacks.length, failure === 3 ? 1 : 0);
  }
  assert.equal(fallbacks.length, 1);
  assert.equal(fallbacks[0].failedCodec, CODEC.HEVC);
  assert.equal(fallbacks[0].reason, kind);
  assert.ok(configs.every(c => c.hardwareAcceleration === 'prefer-hardware'));

  // Subsequent HEVC frames are rejected immediately without creating another decoder.
  const before = decoders.length;
  assert.equal(sink.feed(hevcKey), false);
  assert.equal(decoders.length, before);

  // Switching to H.264 after HEVC fallback succeeds immediately with zero backoff.
  behavior.throwDecode = false;
  const h264Key = { codec: CODEC.H264, width: 1920, height: 1080, isKeyframe: true, payload: Uint8Array.of(0, 0, 0, 1, 0x65) };
  assert.equal(sink.feed(h264Key), true);
  assert.equal(sink.codec, CODEC.H264);
  assert.equal(sink.activeCodecString, 'avc1.42E028');
  assert.equal(sink.feed(hevcKey), false);
  assert.equal(sink.feed({ ...h264Key, isKeyframe: false }), true);
  sink.unlockHevcFallback();
  assert.equal(sink.hevcFailed, false);
  assert.equal(sink.hevcDecodeErrors, 0);
  assert.equal(sink.feed(hevcKey), true);
  decoders.at(-1).init.error(new Error('recoverable after retry'));
  assert.equal(sink.hevcDecodeErrors, 1);
  assert.equal(fallbacks.length, 1);
});

test('manual HEVC retry is independent of H.264 backoff after decoder closure', (t) => {
  const { sink, hevcKey, behavior } = hevcHarness(t);
  t.mock.method(globalThis.performance, 'now', () => 1000);
  sink.lockHevcFallback();
  const h264Key = { ...hevcKey, codec: CODEC.H264 };
  behavior.throwDecode = true;
  for (let i = 0; i < 3; i++) assert.throws(() => sink.feed(h264Key), /decode threw/);
  assert.equal(sink.held(), true);
  sink.unlockHevcFallback();
  behavior.throwDecode = false;
  assert.equal(sink.feed(hevcKey), true);
  assert.equal(sink.activeAccel, 'prefer-hardware');
});

for (const mode of ['throw', 'unconfigured']) test('HEVC hardware configure failure (' + mode + ') falls back immediately', (t) => {
  const { sink, hevcKey, configs, errors, fallbacks, behavior } = hevcHarness(t);
  behavior.configure = mode;
  assert.equal(sink.feed(hevcKey), false);
  assert.deepEqual(configs.map(c => [c.codec, c.hardwareAcceleration]), [
    ['hev1.1.6.L120.90', 'prefer-hardware'],
    ['hvc1.1.6.L120.B0', 'prefer-hardware'],
  ]);
  assert.equal(errors.length, 0);
  assert.equal(fallbacks.length, 1);
  assert.equal(fallbacks[0].reason, 'configure_failed');
  assert.equal(sink.hevcFailed, true);
  sink.unlockHevcFallback();
  assert.equal(sink.feed(hevcKey), false);
  assert.equal(fallbacks.length, 2, 'a genuine configuration failure falls back again after manual retry');
});

test('VideoCodecSink enforces MAX_DECODE_QUEUE = 3 and coalesces latest VideoFrame with guaranteed close()', (t) => {
  assert.equal(MAX_DECODE_QUEUE, 3);
  const saved = { VideoDecoder: globalThis.VideoDecoder, EncodedVideoChunk: globalThis.EncodedVideoChunk };
  const decoders = [];
  globalThis.VideoDecoder = class {
    constructor(init) { this.init = init; this.state = 'unconfigured'; this.decodeQueueSize = 0; this.closed = false; decoders.push(this); }
    configure() { this.state = 'configured'; }
    decode() { this.decodeQueueSize += 1; }
    close() { this.closed = true; this.state = 'closed'; }
  };
  globalThis.EncodedVideoChunk = class { constructor(init) { Object.assign(this, init); } };
  t.after(() => Object.assign(globalThis, saved));

  const rafQueue = new Map();
  let nextRaf = 1;
  const drawn = [];
  const sink = new VideoCodecSink((frame) => {
    drawn.push(frame.id);
    if (frame.throwOnDraw) throw new Error('draw failure');
  }, () => {}, {
    coalesce: true,
    scheduleFrame: (cb) => { const id = nextRaf++; rafQueue.set(id, cb); return id; },
    cancelFrame: (id) => { rafQueue.delete(id); },
  });

  const frame = (codec, isKeyframe) => ({ codec, width: 1920, height: 1080, isKeyframe, payload: Uint8Array.of(0, 0, 0, 1, 0x26) });
  // Fill queue up to MAX_DECODE_QUEUE = 3 (1 key + 2 deltas).
  assert.equal(sink.feed(frame(CODEC.HEVC, true)), true);
  assert.equal(sink.feed(frame(CODEC.HEVC, false)), true);
  assert.equal(sink.feed(frame(CODEC.HEVC, false)), true);
  assert.equal(decoders.at(-1).decodeQueueSize, 3);
  // 4th frame (delta) is dropped at MAX_DECODE_QUEUE = 3.
  assert.equal(sink.feed(frame(CODEC.HEVC, false)), false);
  assert.equal(sink.waitKey, true);
  // Fresh keyframe supersedes saturated decoder.
  const saturated = decoders.at(-1);
  assert.equal(sink.feed(frame(CODEC.HEVC, true)), true);
  assert.equal(saturated.closed, true);
  assert.equal(decoders.at(-1).decodeQueueSize, 1);

  // Latest-frame coalescing: f1 and f2 are immediately closed when superseded by f3.
  const mkOut = (id, throwOnDraw = false) => ({ id, throwOnDraw, closed: 0, close() { this.closed += 1; } });
  const f1 = mkOut(1), f2 = mkOut(2), f3 = mkOut(3);
  const dec = decoders.at(-1);
  dec.init.output(f1);
  dec.init.output(f2);
  dec.init.output(f3);
  assert.equal(f1.closed, 1, 'superseded frame 1 must close immediately');
  assert.equal(f2.closed, 1, 'superseded frame 2 must close immediately');
  assert.equal(f3.closed, 0, 'latest pending frame stays open until drawn');
  assert.equal(rafQueue.size, 1);

  // Fire rAF: draws only f3 and closes it immediately after draw.
  const [rafId, cb] = [...rafQueue.entries()][0];
  rafQueue.delete(rafId);
  cb();
  assert.deepEqual(drawn, [3]);
  assert.equal(f3.closed, 1, 'drawn frame must close immediately after draw');

  // Even if draw() throws, frame.close() must still run in finally.
  const f4 = mkOut(4, true);
  dec.init.output(f4);
  const [rafId2, cb2] = [...rafQueue.entries()][0];
  rafQueue.delete(rafId2);
  assert.throws(() => cb2(), /draw failure/);
  assert.equal(f4.closed, 1, 'frame must still close when draw throws');

  // sink.close() immediately closes any queued pending frame and cancels rAF.
  const f5 = mkOut(5);
  dec.init.output(f5);
  assert.equal(rafQueue.size, 1);
  sink.close();
  assert.equal(f5.closed, 1, 'pending frame must close on sink.close()');
  assert.equal(rafQueue.size, 0, 'scheduled rAF must be cancelled on sink.close()');
});


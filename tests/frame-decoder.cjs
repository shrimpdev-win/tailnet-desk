'use strict';
const { test } = require('node:test');
const assert = require('node:assert/strict');
const { deflateSync } = require('node:zlib');
const { decodeRects, bgraToRgba, bgraToRgbaInPlace, CODEC } = require('../ui/scripts/frame-decoder.js');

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

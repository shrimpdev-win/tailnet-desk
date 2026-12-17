'use strict';
const { test } = require('node:test');
const assert = require('node:assert/strict');
const { deflateSync } = require('node:zlib');
const { decodeRects, bgraToRgba, CODEC } = require('../ui/scripts/frame-decoder.js');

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

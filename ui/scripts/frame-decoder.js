/* poll_viewer_frame 바이너리 파서/디코더 — CONTRACTS §8.2 v1 고정 레이아웃.
 *   [0..8] sequence u64 BE · [8..12] monitor_id · [12..16] width · [16..20] height · [20..28] timestamp_ms u64
 *   [28] codec (1 Raw BGRA, 2 zlib BGRA, 3 H.264 Annex-B) · [29] is_keyframe · [30..34] rect_count
 *   [34 .. 34+rc*24] DirtyRect{x,y,width,height,data_offset,data_len} (u32 BE ×6) · 나머지 payload
 * 모든 경계를 그리기 전에 검증하고(부분 적용 금지), 실패 시 예외 → 뷰어가 RequestKeyframe 을 요청합니다. */
(function (root) {
  'use strict';
  const HEADER = 34;
  const RECT = 24;
  const MAX_DIM = 16384;
  const MAX_RECTS = 1 << 16;
  const CODEC = Object.freeze({ RAW: 1, ZLIB: 2, H264: 3 });

  function parseFrame(buf) {
    if (!(buf instanceof ArrayBuffer)) throw new Error('frame: not an ArrayBuffer');
    if (buf.byteLength < HEADER) throw new Error('frame: truncated header');
    const dv = new DataView(buf);
    const f = {
      sequence: dv.getBigUint64(0),
      monitorId: dv.getUint32(8),
      width: dv.getUint32(12),
      height: dv.getUint32(16),
      timestampMs: Number(dv.getBigUint64(20)),
      codec: dv.getUint8(28),
      isKeyframe: dv.getUint8(29) === 1,
      rects: [],
      payload: null,
    };
    const rc = dv.getUint32(30);
    if (f.codec < 1 || f.codec > 3) throw new Error('frame: unknown codec ' + f.codec);
    if (dv.getUint8(29) > 1) throw new Error('frame: bad keyframe flag');
    if (!f.width || !f.height || f.width > MAX_DIM || f.height > MAX_DIM) throw new Error('frame: bad dimensions');
    if (rc > MAX_RECTS) throw new Error('frame: too many rects');
    const payloadStart = HEADER + rc * RECT;
    if (payloadStart > buf.byteLength) throw new Error('frame: truncated rect table');
    const payloadLen = buf.byteLength - payloadStart;
    for (let i = 0; i < rc; i++) {
      const b = HEADER + i * RECT;
      const r = { x: dv.getUint32(b), y: dv.getUint32(b + 4), width: dv.getUint32(b + 8), height: dv.getUint32(b + 12), dataOffset: dv.getUint32(b + 16), dataLen: dv.getUint32(b + 20) };
      if (f.codec !== CODEC.H264) {
        if (!r.width || !r.height || r.x + r.width > f.width || r.y + r.height > f.height) throw new Error('frame: rect exceeds canvas');
        if (r.dataOffset + r.dataLen > payloadLen) throw new Error('frame: rect payload out of range');
        if (f.codec === CODEC.RAW && r.dataLen !== r.width * r.height * 4) throw new Error('frame: raw rect length mismatch');
      }
      f.rects.push(r);
    }
    f.payload = new Uint8Array(buf, payloadStart, payloadLen);
    return f;
  }

  async function inflate(bytes, expected) {
    // Feed a typed array directly. A Blob stream per tile schedules a file read in WebView2.
    const ds = new DecompressionStream('deflate');
    const writer = ds.writable.getWriter(), reader = ds.readable.getReader();
    let out, size = 0;
    async function collect() {
      for (;;) {
        const { done, value } = await reader.read();
        if (done) break;
        if (size + value.length > expected) {
          await reader.cancel();
          throw new Error('frame: inflated length mismatch');
        }
        if (!size && value.length === expected) out = value;
        else {
          if (!out) out = new Uint8Array(expected);
          out.set(value, size);
        }
        size += value.length;
      }
      if (size !== expected) throw new Error('frame: inflated length mismatch');
    }
    await Promise.all([collect(), writer.write(bytes), writer.close()]);
    return out;
  }

  // Inflated buffers are private. Raw payloads can be shared by several rects.
  const littleEndian = new Uint8Array(new Uint32Array([1]).buffer)[0] === 1;
  function bgraToRgbaInPlace(bytes) {
    if (littleEndian && !(bytes.byteOffset & 3)) {
      const words = new Uint32Array(bytes.buffer, bytes.byteOffset, bytes.length / 4);
      for (let i = 0; i < words.length; ++i) {
        const v = words[i];
        words[i] = 0xff000000 | (v & 0xff00) | ((v & 255) << 16) | ((v >>> 16) & 255);
      }
    } else {
      for (let i = 0; i < bytes.length; i += 4) {
        const b = bytes[i];
        bytes[i] = bytes[i + 2];
        bytes[i + 2] = b;
        bytes[i + 3] = 255;
      }
    }
    return new Uint8ClampedArray(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  }

  function bgraToRgba(src) {
    return bgraToRgbaInPlace(new Uint8Array(src));
  }

  async function decodeRects(f) {
    const out = [];
    const decode = async r => {
      const slice = f.payload.subarray(r.dataOffset, r.dataOffset + r.dataLen);
      const rgba = f.codec === CODEC.ZLIB
        ? bgraToRgbaInPlace(await inflate(slice, r.width * r.height * 4)) : bgraToRgba(slice);
      return { x: r.x, y: r.y, width: r.width, height: r.height, rgba };
    };
    // Bound outstanding streams even for older peers with many small tiles.
    for (let i = 0; i < f.rects.length; i += 16) {
      out.push(...await Promise.all(f.rects.slice(i, i + 16).map(decode)));
    }
    return out;
  }

  /** H.264 Annex-B → WebCodecs VideoDecoder (하드웨어 우선) → ctx.drawImage(frame) 후 즉시 frame.close() */
  class H264Sink {
    constructor(draw, onError) {
      this.draw = draw;
      this.onError = onError;
      this.decoder = null;
      this.waitKey = true;
      this.dims = '';
    }
    static supported() { return typeof root.VideoDecoder === 'function'; }
    ensure(width, height) {
      const dims = width + 'x' + height;
      if (this.decoder && this.decoder.state !== 'closed' && this.dims === dims) return;
      this.close();
      this.dims = dims;
      this.waitKey = true;
      this.decoder = new root.VideoDecoder({
        output: (frame) => { try { this.draw(frame); } finally { frame.close(); } },
        error: (e) => { this.waitKey = true; if (this.onError) this.onError(e); },
      });
      this.decoder.configure({ codec: 'avc1.42E01E', codedWidth: width, codedHeight: height, hardwareAcceleration: 'prefer-hardware', optimizeForLatency: true });
    }
    feed(f) {
      if (!H264Sink.supported()) throw new Error('WebCodecs VideoDecoder 미지원');
      this.ensure(f.width, f.height);
      if (this.waitKey && !f.isKeyframe) return false;
      this.waitKey = false;
      this.decoder.decode(new root.EncodedVideoChunk({ type: f.isKeyframe ? 'key' : 'delta', timestamp: f.timestampMs * 1000, data: f.payload }));
      return true;
    }
    close() { if (this.decoder && this.decoder.state !== 'closed') { try { this.decoder.close(); } catch (e) { /* 무시 */ } } this.decoder = null; }
  }

  const api = { HEADER, RECT, CODEC, parseFrame, decodeRects, bgraToRgba, inflate, H264Sink };
  root.TD = root.TD || {};
  root.TD.frame = api;
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
})(typeof window !== 'undefined' ? window : globalThis);

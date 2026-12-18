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
    let area = 0;
    for (let i = 0; i < rc; i++) {
      const b = HEADER + i * RECT;
      const r = { x: dv.getUint32(b), y: dv.getUint32(b + 4), width: dv.getUint32(b + 8), height: dv.getUint32(b + 12), dataOffset: dv.getUint32(b + 16), dataLen: dv.getUint32(b + 20) };
      if (f.codec !== CODEC.H264) {
        if (!r.width || !r.height || r.x + r.width > f.width || r.y + r.height > f.height) throw new Error('frame: rect exceeds canvas');
        if (r.dataOffset + r.dataLen > payloadLen) throw new Error('frame: rect payload out of range');
        if (f.codec === CODEC.RAW && r.dataLen !== r.width * r.height * 4) throw new Error('frame: raw rect length mismatch');
        // Overlapping tiles would otherwise inflate far more than one screen (compression bomb).
        area += r.width * r.height;
        if (area > f.width * f.height) throw new Error('frame: rect area exceeds canvas');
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

  // Inflated buffers are private. Owned RAW payloads with disjoint rects can also convert in place.
  const littleEndian = new Uint8Array(new Uint32Array([1]).buffer)[0] === 1;
  function bgraToRgbaInPlace(bytes) {
    if (littleEndian && !(bytes.byteOffset & 3)) {
      const words = new Uint32Array(bytes.buffer, bytes.byteOffset, bytes.length >>> 2);
      for (let i = 0; i < words.length; ++i) {
        const v = words[i];
        words[i] = 0xff000000 | (v & 0xff00) | ((v & 255) << 16) | ((v >>> 16) & 255);
      }
    } else {
      for (let i = 0; i + 3 < bytes.length; i += 4) {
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

  function rawSlicesDisjoint(rects) {
    if (rects.length <= 1) return true;
    let ordered = true, prevEnd = 0;
    for (let i = 0; i < rects.length; i++) {
      const r = rects[i];
      if (r.dataOffset < prevEnd) { ordered = false; break; }
      prevEnd = r.dataOffset + r.dataLen;
    }
    if (ordered) return true;
    const spans = rects.map(r => [r.dataOffset, r.dataOffset + r.dataLen]).sort((a, b) => a[0] - b[0]);
    for (let i = 1; i < spans.length; i++) if (spans[i][0] < spans[i - 1][1]) return false;
    return true;
  }

  async function decodeRects(f, opts) {
    if (f.codec !== CODEC.ZLIB) {
      const inPlace = f.codec === CODEC.RAW && !!(opts?.inPlace || f.owned) && rawSlicesDisjoint(f.rects);
      return f.rects.map(r => {
        const slice = f.payload.subarray(r.dataOffset, r.dataOffset + r.dataLen);
        const rgba = inPlace ? bgraToRgbaInPlace(slice) : bgraToRgba(slice);
        return { x: r.x, y: r.y, width: r.width, height: r.height, rgba };
      });
    }
    const out = [];
    const decode = async r => {
      const slice = f.payload.subarray(r.dataOffset, r.dataOffset + r.dataLen);
      const rgba = bgraToRgbaInPlace(await inflate(slice, r.width * r.height * 4));
      return { x: r.x, y: r.y, width: r.width, height: r.height, rgba };
    };
    // Bound outstanding streams even for older peers with many small tiles.
    for (let i = 0; i < f.rects.length; i += 16) {
      out.push(...await Promise.all(f.rects.slice(i, i + 16).map(decode)));
    }
    return out;
  }

  const H264_ACCEL = Object.freeze(['prefer-hardware', 'prefer-software', 'no-preference']);
  // One native FIFO (MAX_QUEUED_FRAMES in state.rs) can arrive in a burst.
  const MAX_DECODE_QUEUE = 9;
  const HW_FALLBACK_ERRORS = 2;
  // Repeated decoder failures wait 200ms, 400ms, ... 5s. Sustained output clears the history.
  const BACKOFF_MIN_MS = 200;
  const BACKOFF_MAX_MS = 5000;
  const HEALTHY_OUTPUTS = 30;
  const HEALTHY_MS = 5000;
  const clock = () => root.performance.now();

  function h264CodecFor(width, height) {
    const mbs = Math.ceil((width || 0) / 16) * Math.ceil((height || 0) / 16);
    if (mbs <= 3600) return 'avc1.42E01F'; // Level 3.1 (<= 720p)
    if (mbs <= 8192) return 'avc1.42E028'; // Level 4.0 (<= 1080p)
    if (mbs <= 36864) return 'avc1.42E033'; // Level 5.1 (<= 4K)
    return 'avc1.42E03C'; // Level 6.0 (> 4K)
  }

  /** H.264 Annex-B → WebCodecs VideoDecoder (HW→SW→no-preference 폴백 · 큐 백프레셔) → ctx.drawImage(frame) 후 즉시 frame.close() */
  class H264Sink {
    constructor(draw, onError) {
      this.draw = draw;
      this.onError = onError;
      this.decoder = null;
      this.waitKey = true;
      this.dims = '';
      this.accelIndex = 0;
      this.activeAccel = null;
      this.consecutiveErrors = 0;
      this.errorStreak = 0;
      this.backoffLevel = 0;
      this.holdUntil = 0;
      this.lastErrorAt = 0;
      this.goodOutputs = 0;
    }
    /** True while the backoff after repeated errors is still running. */
    held() { return clock() < this.holdUntil; }
    /** Records one decoder failure and returns how long recovery has to wait.
     *  The first failure and a switch to the next decoder preference retry at once. */
    penalize() {
      this.waitKey = true;
      this.errorStreak += 1;
      this.goodOutputs = 0;
      this.lastErrorAt = clock();
      this.consecutiveErrors += 1;
      let switched = false;
      if (this.consecutiveErrors >= HW_FALLBACK_ERRORS && this.accelIndex < H264_ACCEL.length - 1) {
        this.accelIndex += 1;
        this.consecutiveErrors = 0;
        switched = true;
      }
      const delay = switched || this.errorStreak === 1 ? 0
        : Math.min(BACKOFF_MAX_MS, BACKOFF_MIN_MS * 2 ** this.backoffLevel++);
      this.holdUntil = this.lastErrorAt + delay;
      return delay;
    }
    static supported() { return typeof root.VideoDecoder === 'function'; }
    static codecFor(width, height) { return h264CodecFor(width, height); }
    ensure(width, height) {
      const dims = width + 'x' + height;
      if (this.decoder && this.decoder.state === 'configured' && this.dims === dims) return;
      this.close();
      const codec = h264CodecFor(width, height);
      let lastErr = null;
      for (let i = this.accelIndex; i < H264_ACCEL.length; i++) {
        const hardwareAcceleration = H264_ACCEL[i];
        let dec = null;
        try {
          dec = new root.VideoDecoder({
            output: (frame) => {
              if (this.decoder !== dec) { frame.close(); return; }
              this.consecutiveErrors = 0;
              if (this.errorStreak && (++this.goodOutputs >= HEALTHY_OUTPUTS || clock() - this.holdUntil >= HEALTHY_MS)) {
                this.errorStreak = this.backoffLevel = this.holdUntil = 0;
              }
              try { this.draw(frame); } finally { frame.close(); }
            },
            error: (e) => {
              if (this.decoder !== dec) return;
              const delay = this.penalize();
              this.close();
              // The callback asks for a keyframe, so it waits out the same delay.
              if (!this.onError) return;
              if (delay) root.setTimeout(() => this.onError(e), delay);
              else this.onError(e);
            },
          });
          dec.configure({ codec, codedWidth: width, codedHeight: height, hardwareAcceleration, optimizeForLatency: true });
          if (dec.state !== 'configured') throw new Error('VideoDecoder not configured');
          this.decoder = dec;
          this.dims = dims;
          this.waitKey = true;
          this.accelIndex = i;
          this.activeAccel = hardwareAcceleration;
          return;
        } catch (e) {
          lastErr = e;
          if (dec && dec.state !== 'closed') { try { dec.close(); } catch (_) { /* 무시 */ } }
          this.close();
        }
      }
      throw lastErr || new Error('VideoDecoder configure failed');
    }
    feed(f) {
      if (!H264Sink.supported()) throw new Error('WebCodecs VideoDecoder 미지원');
      if (!f || !f.payload || !f.payload.byteLength) {
        this.waitKey = true;
        return false;
      }
      if (this.held()) {
        this.waitKey = true;
        return false;
      }
      this.ensure(f.width, f.height);
      if (this.waitKey && !f.isKeyframe) return false;
      if (this.decoder.decodeQueueSize >= MAX_DECODE_QUEUE) {
        if (!f.isKeyframe) {
          this.waitKey = true;
          return false;
        }
        // A fresh IDR supersedes the backlog. Keep even keyframe bursts bounded
        // and invalidate callbacks from the saturated decoder.
        this.close();
        this.ensure(f.width, f.height);
      }
      this.waitKey = false;
      try {
        this.decoder.decode(new root.EncodedVideoChunk({
          type: f.isKeyframe ? 'key' : 'delta',
          timestamp: (f.timestampMs || 0) * 1000,
          data: f.payload,
        }));
      } catch (e) {
        this.penalize();
        this.close();
        throw e;
      }
      return true;
    }
    close() {
      const dec = this.decoder;
      this.decoder = null;
      this.dims = '';
      this.waitKey = true;
      this.activeAccel = null;
      if (dec && dec.state !== 'closed') {
        try { dec.close(); } catch (e) { /* 무시 */ }
      }
    }
  }

  const api = { HEADER, RECT, CODEC, H264_ACCEL, MAX_DECODE_QUEUE, h264CodecFor, parseFrame, decodeRects, bgraToRgba, bgraToRgbaInPlace, inflate, H264Sink };
  root.TD = root.TD || {};
  root.TD.frame = api;
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
})(typeof window !== 'undefined' ? window : globalThis);

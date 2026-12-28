/* poll_viewer_frame 바이너리 파서/디코더 — CONTRACTS §8.2 v1 고정 레이아웃.
 *   [0..8] sequence u64 BE · [8..12] monitor_id · [12..16] width · [16..20] height · [20..28] timestamp_ms u64
 *   [28] codec (1 Raw BGRA, 2 zlib BGRA, 3 H.264 Annex-B, 4 HEVC Annex-B) · [29] is_keyframe · [30..34] rect_count
 *   [34 .. 34+rc*24] DirtyRect{x,y,width,height,data_offset,data_len} (u32 BE ×6) · 나머지 payload
 * 모든 경계를 그리기 전에 검증하고(부분 적용 금지), 실패 시 예외 → 뷰어가 RequestKeyframe 을 요청합니다. */
(function (root) {
  'use strict';
  const HEADER = 34;
  const RECT = 24;
  const MAX_DIM = 16384;
  const MAX_RECTS = 1 << 16;
  const CODEC = Object.freeze({ RAW: 1, ZLIB: 2, H264: 3, HEVC: 4 });
  const isVideoCodec = (codec) => codec === CODEC.H264 || codec === CODEC.HEVC;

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
    if (f.codec < 1 || f.codec > 4) throw new Error('frame: unknown codec ' + f.codec);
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
      if (!isVideoCodec(f.codec)) {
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
  // M0-S3: WebView2 exposes no software HEVC decoder (prefer-software === false).
  const HEVC_ACCEL = Object.freeze(['prefer-hardware']);
  const HEVC_CODECS_1080 = Object.freeze(['hev1.1.6.L120.90', 'hvc1.1.6.L120.B0']);
  const HEVC_CODECS_4K = Object.freeze(['hev1.1.6.L153.90', 'hvc1.1.6.L153.B0', 'hev1.1.6.L120.90', 'hvc1.1.6.L120.B0']);
  // Aligned with native MAX_QUEUED_FRAMES = 3 in state.rs to bound end-to-end latency.
  const MAX_DECODE_QUEUE = 3;
  const HW_FALLBACK_ERRORS = 2;
  const HEVC_DECODE_RETRIES = 2;
  const HEVC_HEALTHY_OUTPUTS = 5;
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

  function hevcCodecsFor(width, height) {
    const mbs = Math.ceil((width || 0) / 16) * Math.ceil((height || 0) / 16);
    return mbs <= 8192 ? HEVC_CODECS_1080 : HEVC_CODECS_4K;
  }

  function hevcCodecFor(width, height) {
    return hevcCodecsFor(width, height)[0];
  }

  async function probeHevc(width = 1920, height = 1080) {
    const VD = root.VideoDecoder;
    if (typeof VD !== 'function' || typeof VD.isConfigSupported !== 'function') return null;
    for (const codec of hevcCodecsFor(width, height)) {
      try {
        const r = await VD.isConfigSupported({
          codec,
          codedWidth: width,
          codedHeight: height,
          hardwareAcceleration: 'prefer-hardware',
          optimizeForLatency: true,
        });
        if (r && r.supported) return codec;
      } catch (e) { /* try next candidate */ }
    }
    return null;
  }

  /** Decode Annex-B with a bounded queue and close superseded frames.
   * H.264 can switch to software with backoff. HEVC retries runtime errors
   * on fresh hardware keyframes, but configuration failure falls back at once. */
  class VideoCodecSink {
    constructor(draw, onError, options) {
      this.draw = draw;
      this.onError = onError;
      this.onCodecFallback = typeof options?.onCodecFallback === 'function' ? options.onCodecFallback : null;
      this.scheduleFrame = typeof options?.scheduleFrame === 'function' ? options.scheduleFrame : null;
      this.cancelFrame = typeof options?.cancelFrame === 'function' ? options.cancelFrame : null;
      this.coalesce = options?.coalesce !== undefined ? !!options.coalesce : true;
      this.decoder = null;
      this.codec = null;
      this.activeCodecString = null;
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
      this.hevcFailed = false;
      this.hevcDecodeErrors = 0;
      this.hevcGoodOutputs = 0;
      this.pendingFrame = null;
      this.rafId = null;
      this.rafScheduled = false;
    }
    /** True while the backoff after repeated errors is still running. */
    held() { return clock() < this.holdUntil; }
    /** Keep HEVC off until an explicit user retry. */
    lockHevcFallback() {
      this.hevcFailed = true;
      if (this.codec === CODEC.HEVC) this.close();
    }
    unlockHevcFallback() {
      // A failed H.264 decoder is already closed, so the normal codec-switch
      // logic in feed() would otherwise miss its outstanding backoff.
      if (this.hevcFailed && !this.decoder) this.resetCodecState();
      this.hevcFailed = false;
      this.hevcDecodeErrors = 0;
    }
    recoverHevcDecode(reason, error) {
      // close() invalidates late callbacks and requires an IDR on the next decoder.
      if (++this.hevcDecodeErrors > HEVC_DECODE_RETRIES) {
        this.triggerHevcFallback(reason, error);
        return;
      }
      this.close();
      if (this.onError) this.onError(error);
    }
    resetCodecState() {
      this.accelIndex = 0;
      this.consecutiveErrors = 0;
      this.errorStreak = 0;
      this.backoffLevel = 0;
      this.holdUntil = 0;
      this.lastErrorAt = 0;
      this.goodOutputs = 0;
    }
    triggerHevcFallback(reason, error) {
      const first = !this.hevcFailed;
      this.hevcFailed = true;
      this.close();
      this.resetCodecState();
      if (!first) return;
      if (this.onCodecFallback) {
        this.onCodecFallback({ failedCodec: CODEC.HEVC, reason, error });
      } else if (this.onError) {
        this.onError(error || new Error('HEVC decode failed: ' + reason));
      }
    }
    dropPendingFrame() {
      if (this.rafScheduled) {
        this.rafScheduled = false;
        const id = this.rafId;
        this.rafId = null;
        if (id != null) {
          const cancel = this.cancelFrame || (typeof root.cancelAnimationFrame === 'function' ? (handle) => root.cancelAnimationFrame(handle) : null);
          if (cancel) { try { cancel(id); } catch (_) { /* 무시 */ } }
        }
      }
      if (this.pendingFrame) {
        const old = this.pendingFrame;
        this.pendingFrame = null;
        try { old.close(); } catch (_) { /* 무시 */ }
      }
    }
    flushPendingFrame() {
      this.rafScheduled = false;
      this.rafId = null;
      const frame = this.pendingFrame;
      this.pendingFrame = null;
      if (!frame) return;
      try { this.draw(frame); } finally { frame.close(); }
    }
    present(frame) {
      const schedule = this.scheduleFrame || (this.coalesce && typeof root.requestAnimationFrame === 'function' ? (cb) => root.requestAnimationFrame(cb) : null);
      if (!schedule) {
        try { this.draw(frame); } finally { frame.close(); }
        return;
      }
      if (this.pendingFrame) {
        const superseded = this.pendingFrame;
        this.pendingFrame = null;
        try { superseded.close(); } catch (_) { /* 무시 */ }
      }
      this.pendingFrame = frame;
      if (!this.rafScheduled) {
        this.rafScheduled = true;
        try {
          this.rafId = schedule(() => this.flushPendingFrame());
        } catch (e) {
          this.rafScheduled = false;
          this.rafId = null;
          this.dropPendingFrame();
          throw e;
        }
      }
    }
    /** Records one H.264 decoder failure and returns how long recovery has to wait.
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
    static codecFor(width, height, codec = CODEC.H264) {
      return codec === CODEC.HEVC ? hevcCodecFor(width, height) : h264CodecFor(width, height);
    }
    static probeHevc(width, height) { return probeHevc(width, height); }
    ensure(width, height, codec = CODEC.H264) {
      const dims = width + 'x' + height;
      if (this.decoder && this.decoder.state === 'configured' && this.dims === dims && this.codec === codec) return true;
      this.close();
      const isHevc = codec === CODEC.HEVC;
      const candidates = isHevc ? hevcCodecsFor(width, height) : [h264CodecFor(width, height)];
      const accels = isHevc ? HEVC_ACCEL : H264_ACCEL;
      const startAccel = isHevc ? 0 : this.accelIndex;
      let lastErr = null;
      for (let i = startAccel; i < accels.length; i++) {
        const hardwareAcceleration = accels[i];
        for (const codecStr of candidates) {
          let dec = null;
          try {
            dec = new root.VideoDecoder({
              output: (frame) => {
                if (this.decoder !== dec) { frame.close(); return; }
                // Some drivers decode every IDR but fail on the next delta.
                if (isHevc && this.hevcDecodeErrors && ++this.hevcGoodOutputs >= HEVC_HEALTHY_OUTPUTS) {
                  this.hevcDecodeErrors = 0;
                }
                this.consecutiveErrors = 0;
                if (this.errorStreak && (++this.goodOutputs >= HEALTHY_OUTPUTS || clock() - this.holdUntil >= HEALTHY_MS)) {
                  this.errorStreak = this.backoffLevel = this.holdUntil = 0;
                }
                this.present(frame);
              },
              error: (e) => {
                if (this.decoder !== dec) return;
                if (isHevc) {
                  this.recoverHevcDecode('decode_error', e);
                  return;
                }
                const delay = this.penalize();
                this.close();
                // The callback asks for a keyframe, so it waits out the same delay.
                if (!this.onError) return;
                if (delay) root.setTimeout(() => this.onError(e), delay);
                else this.onError(e);
              },
            });
            // Annex-B streams carry parameter sets inline, so `description` is omitted.
            dec.configure({ codec: codecStr, codedWidth: width, codedHeight: height, hardwareAcceleration, optimizeForLatency: true });
            if (dec.state !== 'configured') throw new Error('VideoDecoder not configured');
            this.decoder = dec;
            this.codec = codec;
            this.activeCodecString = codecStr;
            this.dims = dims;
            this.waitKey = true;
            if (!isHevc) this.accelIndex = i;
            this.activeAccel = hardwareAcceleration;
            return true;
          } catch (e) {
            lastErr = e;
            if (dec && dec.state !== 'closed') { try { dec.close(); } catch (_) { /* 무시 */ } }
            this.close();
          }
        }
      }
      if (isHevc) {
        this.triggerHevcFallback('configure_failed', lastErr || new Error('HEVC VideoDecoder configure failed'));
        return false;
      }
      throw lastErr || new Error('VideoDecoder configure failed');
    }
    feed(f) {
      if (!VideoCodecSink.supported()) throw new Error('WebCodecs VideoDecoder 미지원');
      if (!f || !f.payload || !f.payload.byteLength) {
        this.waitKey = true;
        return false;
      }
      const codec = f.codec === CODEC.HEVC ? CODEC.HEVC : CODEC.H264;
      if (codec === CODEC.HEVC && (this.hevcFailed || (this.waitKey && !f.isKeyframe))) return false;
      if (this.codec !== null && this.codec !== codec) {
        this.close();
        this.resetCodecState();
      }
      if (this.held()) {
        this.waitKey = true;
        return false;
      }
      if (!this.ensure(f.width, f.height, codec)) return false;
      if (this.waitKey && !f.isKeyframe) return false;
      if (this.decoder.decodeQueueSize >= MAX_DECODE_QUEUE) {
        if (!f.isKeyframe) {
          this.waitKey = true;
          return false;
        }
        // A fresh IDR supersedes the backlog. Keep even keyframe bursts bounded
        // and invalidate callbacks from the saturated decoder.
        this.close();
        if (!this.ensure(f.width, f.height, codec)) return false;
      }
      this.waitKey = false;
      try {
        this.decoder.decode(new root.EncodedVideoChunk({
          type: f.isKeyframe ? 'key' : 'delta',
          timestamp: (f.timestampMs || 0) * 1000,
          data: f.payload,
        }));
      } catch (e) {
        if (codec === CODEC.HEVC) {
          this.recoverHevcDecode('decode_throw', e);
          return false;
        }
        this.penalize();
        this.close();
        throw e;
      }
      return true;
    }
    close() {
      this.dropPendingFrame();
      this.hevcGoodOutputs = 0;
      const dec = this.decoder;
      this.decoder = null;
      this.codec = null;
      this.activeCodecString = null;
      this.dims = '';
      this.waitKey = true;
      this.activeAccel = null;
      if (dec && dec.state !== 'closed') {
        try { dec.close(); } catch (e) { /* 무시 */ }
      }
    }
  }

  const api = {
    HEADER, RECT, CODEC, isVideoCodec, H264_ACCEL, HEVC_ACCEL, MAX_DECODE_QUEUE,
    h264CodecFor, hevcCodecFor, hevcCodecsFor, probeHevc,
    parseFrame, decodeRects, bgraToRgba, bgraToRgbaInPlace, inflate,
    VideoCodecSink,
  };
  root.TD = root.TD || {};
  root.TD.frame = api;
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
})(typeof window !== 'undefined' ? window : globalThis);

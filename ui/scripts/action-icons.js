/* File selection stays in this WebView. Only a rasterized thumbnail is saved. */
(() => {
  'use strict';
  const maxBytes = 5 * 1024 * 1024, maxSide = 4096, size = 64;
  const errors = {
    size: '5 MiB 이하의 아이콘 파일을 선택하세요.',
    dimensions: '가로와 세로가 각각 4096px 이하인 이미지를 선택하세요.',
    type: 'PNG, JPEG, WebP 또는 ICO 파일을 선택하세요.',
    invalid: '이미지를 읽지 못했습니다. 다른 파일을 선택하세요.',
  };
  const fail = (code = 'invalid') => { throw Error(errors[code]); };
  const fourCC = (d, at) => String.fromCharCode(...new Uint8Array(d.buffer, d.byteOffset + at, 4));
  const crcTable = Uint32Array.from({ length: 256 }, (_, x) => {
    for (let i = 0; i < 8; i++) x = (x >>> 1) ^ (x & 1 ? 0xedb88320 : 0);
    return x;
  });
  function bounds(w, h) {
    if (!w || !h) fail();
    if (w > maxSide || h > maxSide) fail('dimensions');
    return [w, h];
  }

  // Read declared dimensions before allowing a decoder to allocate a bitmap.
  function png(d) {
    if (d.getUint32(0) !== 0x89504e47 || d.getUint32(4) !== 0x0d0a1a0a
      || d.getUint32(8) !== 13 || fourCC(d, 12) !== 'IHDR') fail();
    const dims = bounds(d.getUint32(16), d.getUint32(20));
    let hasPixels = false;
    for (let at = 8; at + 12 <= d.byteLength;) {
      const type = fourCC(d, at + 4);
      const length = d.getUint32(at), end = at + length + 8;
      if (end + 4 > d.byteLength || type === 'acTL' || (at !== 8 && type === 'IHDR')) fail();
      // Some decoders tolerate damaged chunks and return partially drawn images.
      let crc = 0xffffffff;
      for (let i = at + 4; i < end; i++) crc = (crc >>> 8) ^ crcTable[(crc ^ d.getUint8(i)) & 255];
      if ((~crc >>> 0) !== d.getUint32(end)) fail();
      if (type === 'IDAT' && length) hasPixels = true;
      at = end + 4;
      if (type === 'IEND') {
        if (length || !hasPixels || at !== d.byteLength) fail();
        return dims;
      }
    }
    fail();
  }
  function jpeg(d) {
    if (d.getUint16(d.byteLength - 2) !== 0xffd9) fail();
    for (let at = 2; at + 4 <= d.byteLength;) {
      if (d.getUint8(at) !== 255) fail();
      while (d.getUint8(at) === 255) at++;
      const marker = d.getUint8(at++), length = d.getUint16(at);
      if (length < 2 || at + length > d.byteLength || marker === 0xda) fail();
      if (marker >= 0xc0 && marker <= 0xcf && ![0xc4, 0xc8, 0xcc].includes(marker)) {
        if (length < 8) fail();
        return bounds(d.getUint16(at + 5), d.getUint16(at + 3));
      }
      at += length;
    }
    fail();
  }
  function webp(d) {
    if (d.getUint32(4, true) + 8 !== d.byteLength || fourCC(d, 8) !== 'WEBP') fail();
    let dimensions;
    const dim24 = offset => d.getUint16(offset, true) + (d.getUint8(offset + 2) << 16) + 1;
    for (let at = 12; at + 8 <= d.byteLength;) {
      const type = fourCC(d, at), length = d.getUint32(at + 4, true);
      const pos = at + 8;
      if (pos + length > d.byteLength || type === 'ANIM' || type === 'ANMF') fail();
      if (type === 'VP8X') {
        if (length !== 10) fail();
        bounds(dim24(pos + 4), dim24(pos + 7));
      } else if (type === 'VP8 ') {
        if (length < 10) fail();
        dimensions = bounds(d.getUint16(pos + 6, true) & 0x3fff, d.getUint16(pos + 8, true) & 0x3fff);
      } else if (type === 'VP8L') {
        if (length < 5 || d.getUint8(pos) !== 0x2f) fail();
        const bits = d.getUint32(pos + 1, true);
        dimensions = bounds((bits & 0x3fff) + 1, ((bits >>> 14) & 0x3fff) + 1);
      }
      at = pos + length + (length & 1);
    }
    if (!dimensions) fail();
  }
  function ico(d) {
    const count = d.getUint16(4, true), end = 6 + count * 16;
    if (!count || end > d.byteLength) fail();
    let remaining = d.byteLength - end;
    for (let i = 6; i < end; i += 16) {
      const w = d.getUint8(i) || 256, h = d.getUint8(i + 1) || 256;
      const len = d.getUint32(i + 8, true), pos = d.getUint32(i + 12, true);
      // Bound total parsing even if malformed entries reference the same data.
      if (pos < end || len < 12 || pos + len > d.byteLength || len > remaining) fail();
      remaining -= len;
      const frame = new DataView(d.buffer, pos, len);
      if (frame.getUint32(0) === 0x89504e47) {
        const [pw, ph] = png(frame);
        if (pw !== w || ph !== h) fail();
      } else {
        const header = frame.getUint32(0, true);
        if (header < 40 || header > len || frame.getInt32(4, true) !== w
          || Math.abs(frame.getInt32(8, true)) !== h * 2) fail();
      }
    }
  }
  function format(d) {
    if (d.getUint32(0) === 0x89504e47) { png(d); return 'image/png'; }
    if (d.getUint16(0) === 0xffd8) { jpeg(d); return 'image/jpeg'; }
    if (fourCC(d, 0) === 'RIFF') { webp(d); return 'image/webp'; }
    if (d.getUint32(0) === 0x00000100) { ico(d); return 'image/x-icon'; }
    fail('type');
  }
  async function thumbnail(file) {
    if (file.size > maxBytes) fail('size');
    if (file.size < 12) fail();
    let url;
    try {
      const bytes = await file.arrayBuffer();
      if (bytes.byteLength !== file.size) fail();
      const type = format(new DataView(bytes));
      const image = new Image();
      url = URL.createObjectURL(new Blob([bytes], { type }));
      image.src = url;
      await image.decode();
      const [w, h] = bounds(image.naturalWidth, image.naturalHeight);
      const canvas = document.createElement('canvas');
      canvas.width = canvas.height = size;
      const ctx = canvas.getContext('2d');
      ctx.imageSmoothingQuality = 'high';
      const scale = size / Math.max(w, h);
      const width = Math.max(1, Math.round(w * scale)), height = Math.max(1, Math.round(h * scale));
      ctx.drawImage(image, Math.floor((size - width) / 2), Math.floor((size - height) / 2), width, height);
      const encoded = canvas.toDataURL('image/png').split(',')[1];
      if (!validCopy(encoded)) fail();
      return encoded;
    } catch (err) {
      if (Object.values(errors).includes(err.message)) throw err;
      fail();
    } finally {
      if (url) URL.revokeObjectURL(url);
    }
  }
  function validCopy(encoded) {
    if (typeof encoded !== 'string' || !encoded || encoded.length > 32768
      || encoded.length % 4 || !/^[A-Za-z0-9+/]+={0,2}$/.test(encoded)) return false;
    try {
      const bytes = Uint8Array.from(atob(encoded), ch => ch.charCodeAt(0));
      const [width, height] = png(new DataView(bytes.buffer));
      return width === size && height === size;
    } catch { return false; }
  }
  window.TD.actionIcons = { thumbnail, validCopy };
})();

/* 4K 확대 렌즈(Magnifying Loupe) — 독립 UI 모듈.
 * 전역 네임스페이스: window.TD.loupe = { DEFAULTS, SHAPES, SIZES, ZOOMS, normalizePrefs, computePlacement, createController }
 * - Alt 홀드 또는 명시 토글로 표시, 활성 상태에서 Alt + Wheel 로 1.5×/2.0×/3.0×/4.0× 실시간 단계 조절
 * - 활성 원격 캔버스의 원본 픽셀을 실제 배율로 2D drawImage 샘플링 + 헤어라인 십자선 + tabular-nums 배율 배지
 * - 화면 4개 모서리/가장자리 자동 반전 배치 + 차단 상태(desktopHeld/privacyPaused/reconnecting)·창 blur 시 즉시 숨김
 * - 외부 loupe.css 의 .td-loupe CSSStyleRule 에 CSS 변수만 기록(DOM 인라인 [style] 속성 0건) */
(function () {
  'use strict';
  const root = typeof window !== 'undefined' ? window : globalThis;
  const TD = (root.TD = root.TD || {});

  const SHAPES = Object.freeze(['square', 'rounded', 'circle']);
  const ZOOMS = Object.freeze([1.5, 2.0, 3.0, 4.0]);

  const RECT_SM = Object.freeze({ width: 240, height: 150 });
  const RECT_MD = Object.freeze({ width: 304, height: 184 });
  const RECT_LG = Object.freeze({ width: 384, height: 232 });
  const CIRCLE_SM = Object.freeze({ width: 184, height: 184 });
  const CIRCLE_MD = Object.freeze({ width: 224, height: 224 });
  const CIRCLE_LG = Object.freeze({ width: 280, height: 280 });

  const SIZES = Object.freeze({
    sm: Object.freeze({ rect: RECT_SM, square: RECT_SM, rounded: RECT_SM, circle: CIRCLE_SM }),
    md: Object.freeze({ rect: RECT_MD, square: RECT_MD, rounded: RECT_MD, circle: CIRCLE_MD }),
    lg: Object.freeze({ rect: RECT_LG, square: RECT_LG, rounded: RECT_LG, circle: CIRCLE_LG }),
  });

  const DEFAULTS = Object.freeze({
    shape: 'square',
    size: 'md',
    zoom: 2.0,
  });

  const EDGE = 12;
  const OFFSET_X = 24;
  const OFFSET_Y = 22;
  const DEFAULT_BG = '#0b0e14';

  function clamp(value, min, max) {
    if (max < min) return min;
    return Math.max(min, Math.min(value, max));
  }

  function matchZoom(value) {
    if (typeof value === 'boolean' || value == null || value === '') return null;
    const n = Number(value);
    if (!Number.isFinite(n)) return null;
    for (let i = 0; i < ZOOMS.length; i++) {
      if (Math.abs(ZOOMS[i] - n) < 1e-6) return ZOOMS[i];
    }
    return null;
  }

  /** 사용자 돋보기 환경설정을 안전하게 정규화합니다. */
  function normalizePrefs(raw) {
    const src = raw && typeof raw === 'object' ? raw : {};
    const shape = SHAPES.includes(src.shape) ? src.shape : DEFAULTS.shape;
    const size = Object.prototype.hasOwnProperty.call(SIZES, src.size) ? src.size : DEFAULTS.size;
    const zoom = matchZoom(src.zoom);
    return {
      shape,
      size,
      zoom: zoom != null ? zoom : DEFAULTS.zoom,
    };
  }

  /** 모양·크기 조합의 CSS 픽셀 크기를 반환합니다. */
  function dimensionsFor(shape, size) {
    const prefs = normalizePrefs({ shape, size });
    const entry = SIZES[prefs.size];
    return prefs.shape === 'circle' ? entry.circle : entry.rect;
  }

  /** 휠 방향에 따라 배율을 [1.5, 2.0, 3.0, 4.0] 범위에서 한 단계 이동합니다(클램핑). */
  function stepZoom(currentZoom, deltaY) {
    const base = matchZoom(currentZoom);
    const current = base != null ? base : DEFAULTS.zoom;
    if (!Number.isFinite(deltaY) || deltaY === 0) return current;
    const index = ZOOMS.indexOf(current);
    const step = deltaY < 0 ? 1 : -1;
    const nextIndex = clamp(index + step, 0, ZOOMS.length - 1);
    return ZOOMS[nextIndex];
  }

  function formatZoom(zoom) {
    const z = matchZoom(zoom);
    return (z != null ? z : DEFAULTS.zoom).toFixed(1) + '×';
  }

  /**
   * 커서 기준 돋보기 위치를 계산합니다. 뷰포트 4개 가장자리·상단 여백(topInset)에서
   * 잘리지 않도록 자동으로 좌우/상하 반전 및 클램핑합니다.
   */
  function computePlacement(cursorX, cursorY, loupeW, loupeH, viewW, viewH, topInset) {
    const vw = Number.isFinite(viewW) && viewW > 0 ? viewW : 0;
    const vh = Number.isFinite(viewH) && viewH > 0 ? viewH : 0;
    const lw = Number.isFinite(loupeW) && loupeW > 0 ? loupeW : RECT_MD.width;
    const lh = Number.isFinite(loupeH) && loupeH > 0 ? loupeH : RECT_MD.height;
    const cx = Number.isFinite(cursorX) ? cursorX : vw / 2;
    const cy = Number.isFinite(cursorY) ? cursorY : vh / 2;

    const requestedTop = Number.isFinite(topInset) && topInset > 0 ? topInset : EDGE;
    const maxLeft = Math.max(0, vw - lw - EDGE);
    const minLeft = vw >= lw + EDGE * 2 ? EDGE : Math.max(0, Math.floor((vw - lw) / 2));
    const clampMaxLeft = vw >= lw + EDGE * 2 ? maxLeft : minLeft;

    const maxTop = Math.max(0, vh - lh - EDGE);
    const effTop = Math.max(EDGE, requestedTop);
    const minTop = vh >= lh + effTop + EDGE ? effTop : Math.max(0, Math.min(effTop, Math.max(0, vh - lh)));
    const clampMaxTop = Math.max(minTop, Math.min(maxTop, Math.max(0, vh - lh)));

    // 수평 배치: 기본 커서 오른쪽, 공간이 부족하면 왼쪽으로 반전
    const rightX = cx + OFFSET_X;
    const leftX = cx - lw - OFFSET_X;
    let x;
    let flippedX;
    if (rightX + lw <= vw - EDGE && rightX >= minLeft) {
      x = rightX;
      flippedX = false;
    } else if (leftX >= minLeft && leftX + lw <= vw - EDGE) {
      x = leftX;
      flippedX = true;
    } else {
      const spaceRight = vw - EDGE - cx;
      const spaceLeft = cx - EDGE;
      if (spaceLeft > spaceRight) {
        x = leftX;
        flippedX = true;
      } else {
        x = rightX;
        flippedX = false;
      }
    }
    x = Math.round(clamp(x, minLeft, clampMaxLeft));

    // 수직 배치: 기본 커서 위쪽, 상단 여백(topInset)에 걸리면 아래쪽으로 반전
    const aboveY = cy - lh - OFFSET_Y;
    const belowY = cy + OFFSET_Y;
    let y;
    let flippedY;
    if (aboveY >= minTop && aboveY + lh <= vh - EDGE) {
      y = aboveY;
      flippedY = false;
    } else if (belowY + lh <= vh - EDGE && belowY >= minTop) {
      y = belowY;
      flippedY = true;
    } else {
      const spaceAbove = cy - minTop;
      const spaceBelow = vh - EDGE - cy;
      if (spaceBelow >= spaceAbove) {
        y = belowY;
        flippedY = true;
      } else {
        y = aboveY;
        flippedY = false;
      }
    }
    y = Math.round(clamp(y, minTop, clampMaxTop));

    return {
      x,
      y,
      width: lw,
      height: lh,
      flippedX,
      flippedY,
      sideX: flippedX ? 'left' : 'right',
      sideY: flippedY ? 'below' : 'above',
    };
  }

  function findLoupeRule(doc) {
    if (!doc) return null;
    const sheets = [];
    try {
      const link = doc.querySelector && doc.querySelector('link[rel="stylesheet"][href$="styles/loupe.css"]');
      if (link && link.sheet) sheets.push(link.sheet);
    } catch { /* cross-origin or synthetic DOM */ }
    try {
      if (doc.styleSheets) {
        for (let i = 0; i < doc.styleSheets.length; i++) {
          const s = doc.styleSheets[i];
          if (s && !sheets.includes(s)) sheets.push(s);
        }
      }
    } catch { /* ignore */ }
    for (let i = 0; i < sheets.length; i++) {
      try {
        const rules = sheets[i].cssRules;
        if (!rules) continue;
        for (let j = 0; j < rules.length; j++) {
          if (rules[j] && rules[j].selectorText === '.td-loupe') return rules[j];
        }
      } catch { /* ignore inaccessible sheet */ }
    }
    return null;
  }

  function resolveTarget(raw) {
    if (!raw || typeof raw !== 'object') return null;
    if (raw.canvas && typeof raw.canvas === 'object') {
      return {
        canvas: raw.canvas,
        rect: raw.rect || null,
        contentRect: raw.contentRect || null,
        objectFit: typeof raw.objectFit === 'string' ? raw.objectFit : null,
      };
    }
    return { canvas: raw, rect: null, contentRect: null, objectFit: null };
  }

  function readObjectFit(canvas, cache) {
    if (cache && cache.has(canvas)) return cache.get(canvas);
    let objectFit = '';
    try {
      if (typeof getComputedStyle === 'function') {
        objectFit = getComputedStyle(canvas).objectFit || '';
      }
    } catch { /* ignore */ }
    if (cache) cache.set(canvas, objectFit);
    return objectFit;
  }

  function getCanvasContentRect(target, objectFitCache) {
    const t = resolveTarget(target);
    const canvas = t && t.canvas;
    if (!canvas || !canvas.width || !canvas.height) return null;
    const cr = t.contentRect;
    if (cr && cr.width > 0 && cr.height > 0) {
      return {
        left: cr.left,
        top: cr.top,
        width: cr.width,
        height: cr.height,
        scaleX: cr.scaleX > 0 ? cr.scaleX : cr.width / canvas.width,
        scaleY: cr.scaleY > 0 ? cr.scaleY : cr.height / canvas.height,
      };
    }
    const rect = t.rect || (typeof canvas.getBoundingClientRect === 'function' ? canvas.getBoundingClientRect() : null);
    if (!rect || !rect.width || !rect.height) return null;
    const objectFit = t.objectFit != null ? t.objectFit : readObjectFit(canvas, objectFitCache);
    if (objectFit === 'contain') {
      const scale = Math.min(rect.width / canvas.width, rect.height / canvas.height);
      const width = canvas.width * scale;
      const height = canvas.height * scale;
      return {
        left: rect.left + (rect.width - width) / 2,
        top: rect.top + (rect.height - height) / 2,
        width,
        height,
        scaleX: scale,
        scaleY: scale,
      };
    }
    return {
      left: rect.left,
      top: rect.top,
      width: rect.width,
      height: rect.height,
      scaleX: rect.width / canvas.width,
      scaleY: rect.height / canvas.height,
    };
  }

  function isTextInputTarget(target) {
    if (!target || typeof target !== 'object') return false;
    const tag = typeof target.tagName === 'string' ? target.tagName.toUpperCase() : '';
    if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT') return true;
    return !!target.isContentEditable;
  }

  function makeEl(doc, tag, className, attrs) {
    const el = doc.createElement(tag);
    if (className) el.className = className;
    if (attrs) {
      for (const [k, v] of Object.entries(attrs)) {
        if (v === false || v == null) continue;
        el.setAttribute(k, v === true ? '' : String(v));
      }
    }
    return el;
  }

  /**
   * 4K 확대 렌즈 런타임 컨트롤러를 생성합니다.
   * @param {object} opts
   * @param {Element} [opts.stage] 돋보기 오버레이가 붙을 컨테이너(없으면 document.body)
   * @param {(x?: number|null, y?: number|null) => HTMLCanvasElement|null} opts.getActiveCanvas 현재 포인터(또는 활성) 원격 캔버스 반환
   * @param {() => object} [opts.getPrefs] 저장된 돋보기 설정 반환
   * @param {(nextPrefs: object) => void} [opts.onPrefsChange] Alt+Wheel 등으로 배율 변경 시 호출
   * @param {() => void} [opts.onUnpin] 고정이 스스로 풀림(메뉴 열림 · 창 포커스 잃음 · 화면 차단 등)
   * @param {() => boolean} [opts.isBlocked] desktopHeld · privacyPaused · reconnecting 등 차단 여부
   * @param {() => number} [opts.getTopInset] 상단 플로팅 바 회피 여백(px)
   */
  const ALT_TAP_MS = 300;
  function createController(opts) {
    const o = opts || {};
    const doc = (o.stage && o.stage.ownerDocument) || root.document;
    const win = (doc && doc.defaultView) || root;
    const host = o.stage || (doc && doc.body);
    if (!doc || !host) throw new Error('TD.loupe.createController requires a DOM document');

    const getActiveCanvas = typeof o.getActiveCanvas === 'function' ? o.getActiveCanvas : () => null;
    const readExternalPrefs = typeof o.getPrefs === 'function' ? o.getPrefs : null;
    const onPrefsChange = typeof o.onPrefsChange === 'function' ? o.onPrefsChange : null;
    const onUnpin = typeof o.onUnpin === 'function' ? o.onUnpin : null;
    const isBlocked = typeof o.isBlocked === 'function' ? o.isBlocked : () => false;
    const getTopInset = typeof o.getTopInset === 'function' ? o.getTopInset : () => 56;

    let cachedPrefs = normalizePrefs(readExternalPrefs ? readExternalPrefs() : null);
    let pendingZoom = null;
    let pendingBaseZoom = null;
    let altHeld = false;
    let altSince = 0;
    let altUsed = false;
    let pinned = false;
    let visible = false;
    let destroyed = false;
    let rafId = 0;
    let dirty = false;
    let hasPointer = false;
    let cursorX = 0;
    let cursorY = 0;
    let lastPlacement = null;
    let lastSourceCanvas = null;
    let loupeRule = findLoupeRule(doc);
    const objectFitCache = new Map();

    const el = makeEl(doc, 'div', 'td-loupe', {
      role: 'presentation',
      'aria-hidden': 'true',
      'data-shape': cachedPrefs.shape,
      'data-size': cachedPrefs.size,
    });
    el.hidden = true;

    const canvas = makeEl(doc, 'canvas', 'td-loupe-canvas');
    const cross = makeEl(doc, 'span', 'td-loupe-cross', { 'aria-hidden': 'true' });
    const badge = makeEl(doc, 'span', 'td-loupe-badge', { 'aria-hidden': 'true' });
    badge.textContent = formatZoom(cachedPrefs.zoom);
    el.append(canvas, cross, badge);
    host.append(el);

    const ctx = typeof canvas.getContext === 'function' ? canvas.getContext('2d', { alpha: false }) : null;

    function currentPrefs() {
      if (readExternalPrefs) {
        const ext = normalizePrefs(readExternalPrefs());
        if (pendingZoom != null) {
          if (ext.zoom === pendingZoom || ext.zoom !== pendingBaseZoom) {
            pendingZoom = null;
            pendingBaseZoom = null;
            cachedPrefs = ext;
          } else {
            cachedPrefs = { shape: ext.shape, size: ext.size, zoom: pendingZoom };
          }
        } else {
          cachedPrefs = ext;
        }
      }
      return cachedPrefs;
    }

    function writePosition(x, y) {
      const pxX = x + 'px';
      const pxY = y + 'px';
      if (!loupeRule) loupeRule = findLoupeRule(doc);
      if (loupeRule && loupeRule.style) {
        if (loupeRule.style.getPropertyValue('--td-loupe-x') !== pxX) {
          loupeRule.style.setProperty('--td-loupe-x', pxX);
        }
        if (loupeRule.style.getPropertyValue('--td-loupe-y') !== pxY) {
          loupeRule.style.setProperty('--td-loupe-y', pxY);
        }
        return;
      }
      // loupe.css 가 없는 순수 단위 테스트 환경 폴백
      if (el.style && typeof el.style.setProperty === 'function') {
        el.style.setProperty('--td-loupe-x', pxX);
        el.style.setProperty('--td-loupe-y', pxY);
      }
    }

    function syncVisualAttrs(prefs) {
      if (el.dataset.shape !== prefs.shape) el.dataset.shape = prefs.shape;
      if (el.dataset.size !== prefs.size) el.dataset.size = prefs.size;
      const label = formatZoom(prefs.zoom);
      if (badge.textContent !== label) badge.textContent = label;
    }

    function cancelRender() {
      if (rafId && typeof win.cancelAnimationFrame === 'function') {
        win.cancelAnimationFrame(rafId);
      }
      rafId = 0;
      dirty = false;
    }

    function scheduleRender() {
      if (destroyed || !visible) return;
      dirty = true;
      if (rafId) return;
      if (typeof win.requestAnimationFrame !== 'function') {
        dirty = false;
        renderNow();
        return;
      }
      rafId = win.requestAnimationFrame(() => {
        rafId = 0;
        if (destroyed || !visible || !dirty) return;
        dirty = false;
        renderNow();
      });
    }

    function hide() {
      const wasPinned = pinned;
      altHeld = false;
      pinned = false;
      lastSourceCanvas = null;
      cancelRender();
      if (visible || !el.hidden) {
        visible = false;
        el.hidden = true;
        el.removeAttribute('data-active');
        writePosition(-9999, -9999);
      }
      if (wasPinned && onUnpin) onUnpin();
    }

    function renderNow() {
      if (destroyed) return;
      cancelRender();
      if (isBlocked() || (TD.dialogOpen && TD.dialogOpen())) {
        hide();
        return;
      }
      const target = resolveTarget(getActiveCanvas(hasPointer ? cursorX : null, hasPointer ? cursorY : null));
      const src = target && target.canvas;
      if (!src || !src.width || !src.height) {
        hide();
        return;
      }
      lastSourceCanvas = src;

      const prefs = currentPrefs();
      syncVisualAttrs(prefs);
      const dims = dimensionsFor(prefs.shape, prefs.size);
      const content = getCanvasContentRect(target, objectFitCache);
      const vw = Number.isFinite(win.innerWidth) && win.innerWidth > 0 ? win.innerWidth : (content ? content.left + content.width : 1280);
      const vh = Number.isFinite(win.innerHeight) && win.innerHeight > 0 ? win.innerHeight : (content ? content.top + content.height : 720);

      if (!hasPointer) {
        if (content) {
          cursorX = content.left + content.width / 2;
          cursorY = content.top + content.height / 2;
        } else {
          cursorX = vw / 2;
          cursorY = vh / 2;
        }
      }

      const placement = computePlacement(cursorX, cursorY, dims.width, dims.height, vw, vh, getTopInset());
      lastPlacement = placement;
      writePosition(placement.x, placement.y);
      el.hidden = false;
      el.dataset.active = 'true';

      if (!ctx || !content || !content.width || !content.height) return;

      const dpr = Math.min(Math.max(Number(win.devicePixelRatio) || 1, 1), 2);
      const targetW = Math.max(1, Math.round(dims.width * dpr));
      const targetH = Math.max(1, Math.round(dims.height * dpr));
      if (canvas.width !== targetW) canvas.width = targetW;
      if (canvas.height !== targetH) canvas.height = targetH;

      if (typeof ctx.setTransform === 'function') ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
      ctx.fillStyle = DEFAULT_BG;
      ctx.fillRect(0, 0, dims.width, dims.height);

      // 현재 표시 배율 기준 실제 zoom 배율로 원본 캔버스 픽셀을 직접 샘플링합니다.
      const srcCenterX = ((cursorX - content.left) / content.width) * src.width;
      const srcCenterY = ((cursorY - content.top) / content.height) * src.height;
      const srcW = (dims.width / prefs.zoom) / content.scaleX;
      const srcH = (dims.height / prefs.zoom) / content.scaleY;
      if (!(srcW > 0) || !(srcH > 0)) return;

      const sx = srcCenterX - srcW / 2;
      const sy = srcCenterY - srcH / 2;
      const clampedSx = Math.max(0, sx);
      const clampedSy = Math.max(0, sy);
      const clampedEx = Math.min(src.width, sx + srcW);
      const clampedEy = Math.min(src.height, sy + srcH);
      const clampedSw = clampedEx - clampedSx;
      const clampedSh = clampedEy - clampedSy;
      if (clampedSw <= 0 || clampedSh <= 0) return;

      const dx = ((clampedSx - sx) / srcW) * dims.width;
      const dy = ((clampedSy - sy) / srcH) * dims.height;
      const dw = (clampedSw / srcW) * dims.width;
      const dh = (clampedSh / srcH) * dims.height;

      ctx.imageSmoothingEnabled = true;
      if ('imageSmoothingQuality' in ctx) ctx.imageSmoothingQuality = 'high';
      ctx.drawImage(src, clampedSx, clampedSy, clampedSw, clampedSh, dx, dy, dw, dh);
    }

    function activate() {
      if (destroyed) return false;
      if (isBlocked() || (TD.dialogOpen && TD.dialogOpen())) {
        hide();
        return false;
      }
      const target = resolveTarget(getActiveCanvas(hasPointer ? cursorX : null, hasPointer ? cursorY : null));
      const src = target && target.canvas;
      if (!src || !src.width || !src.height) {
        hide();
        return false;
      }
      visible = true;
      renderNow();
      return visible;
    }

    function notifyFrame(updatedCanvas) {
      if (destroyed || !visible) return;
      if (updatedCanvas && lastSourceCanvas && updatedCanvas !== lastSourceCanvas) return;
      scheduleRender();
    }

    function show() {
      pinned = true;
      return activate();
    }

    function setPinned(next) {
      if (next) return show();
      pinned = false;
      if (!altHeld) hide();
      return visible;
    }

    function toggle() {
      return setPinned(!pinned);
    }

    function sync() {
      if (destroyed) return;
      objectFitCache.clear();
      if (isBlocked() || (TD.dialogOpen && TD.dialogOpen())) {
        hide();
        return;
      }
      const prefs = currentPrefs();
      syncVisualAttrs(prefs);
      if (visible) renderNow();
    }

    function onPointerMove(e) {
      if (destroyed) return;
      if (Number.isFinite(e.clientX) && Number.isFinite(e.clientY)) {
        cursorX = e.clientX;
        cursorY = e.clientY;
        hasPointer = true;
      }
      if (visible) scheduleRender();
    }

    function onResize() {
      objectFitCache.clear();
      if (destroyed || !visible) return;
      scheduleRender();
    }

    function onKeyDown(e) {
      if (destroyed) return;
      if (e.key !== 'Alt') {
        if (altHeld && !pinned) hide();
        return;
      }
      if (e.repeat) return;
      altUsed = false;
      altSince = 0;
      if (e.ctrlKey || e.metaKey || e.shiftKey) return;
      if (isTextInputTarget(e.target)) return;
      if (isBlocked() || (TD.dialogOpen && TD.dialogOpen())) {
        hide();
        return;
      }
      altHeld = true;
      if (activate()) altSince = Date.now();
    }

    function onKeyUp(e) {
      if (destroyed) return;
      if (e.key !== 'Alt') return;
      altHeld = false;
      if (!pinned) hide();
    }

    function onWheel(e) {
      if (destroyed || !visible || !e.altKey) return;
      if (isBlocked() || (TD.dialogOpen && TD.dialogOpen())) {
        hide();
        return;
      }
      if (typeof e.preventDefault === 'function') e.preventDefault();
      if (typeof e.stopPropagation === 'function') e.stopPropagation();
      altUsed = true;

      const prefs = currentPrefs();
      const nextZoom = stepZoom(prefs.zoom, e.deltaY);
      if (nextZoom === prefs.zoom) return;
      const nextPrefs = { shape: prefs.shape, size: prefs.size, zoom: nextZoom };
      if (readExternalPrefs) {
        if (pendingBaseZoom == null) pendingBaseZoom = normalizePrefs(readExternalPrefs()).zoom;
        pendingZoom = nextZoom;
      }
      cachedPrefs = nextPrefs;
      if (onPrefsChange) onPrefsChange({ ...nextPrefs });
      syncVisualAttrs(nextPrefs);
      renderNow();
    }

    function onBlur() {
      hide();
    }

    function onVisibilityChange() {
      if (doc.hidden) hide();
    }

    win.addEventListener('pointermove', onPointerMove, { passive: true });
    win.addEventListener('keydown', onKeyDown);
    win.addEventListener('keyup', onKeyUp);
    win.addEventListener('wheel', onWheel, { passive: false, capture: true });
    win.addEventListener('blur', onBlur);
    win.addEventListener('resize', onResize);
    if (doc.addEventListener) doc.addEventListener('visibilitychange', onVisibilityChange);

    function destroy() {
      if (destroyed) return;
      hide();
      destroyed = true;
      objectFitCache.clear();
      win.removeEventListener('pointermove', onPointerMove, { passive: true });
      win.removeEventListener('keydown', onKeyDown);
      win.removeEventListener('keyup', onKeyUp);
      win.removeEventListener('wheel', onWheel, { passive: false, capture: true });
      win.removeEventListener('blur', onBlur);
      win.removeEventListener('resize', onResize);
      if (doc.removeEventListener) doc.removeEventListener('visibilitychange', onVisibilityChange);
      if (el.remove) el.remove();
    }

    return {
      el,
      canvas,
      badge,
      show,
      hide,
      toggle,
      setPinned,
      isActive: () => visible,
      isPinned: () => pinned,
      // 방금 놓은 Alt 가 렌즈용이었는지. 짧게 톡 누른 Alt 는 원격 PC 의 메뉴 키다.
      tookAlt: () => altUsed || (altSince > 0 && Date.now() - altSince >= ALT_TAP_MS),
      getPrefs: () => ({ ...currentPrefs() }),
      getPlacement: () => (lastPlacement ? { ...lastPlacement } : null),
      refresh: renderNow,
      notifyFrame,
      sync,
      destroy,
    };
  }

  const api = Object.freeze({
    DEFAULTS,
    SHAPES,
    SIZES,
    ZOOMS,
    normalizePrefs,
    dimensionsFor,
    stepZoom,
    formatZoom,
    computePlacement,
    createController,
  });

  TD.loupe = api;
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
})();

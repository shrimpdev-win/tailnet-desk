// Standalone unit tests for TailnetDesk v1.3.0 Wave 1 UI modules:
// - ui/scripts/loupe.js + ui/styles/loupe.css
// - ui/scripts/launcher-filters.js + ui/styles/launcher-filters.css
// Run via: node tests/v13-loupe-filters.cjs (zero external npm packages required).
'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const ROOT = path.resolve(__dirname, '..');
const LOUPE_JS = path.join(ROOT, 'ui', 'scripts', 'loupe.js');
const LOUPE_CSS = path.join(ROOT, 'ui', 'styles', 'loupe.css');
const FILTER_JS = path.join(ROOT, 'ui', 'scripts', 'launcher-filters.js');
const FILTER_CSS = path.join(ROOT, 'ui', 'styles', 'launcher-filters.css');

/* ---------- Lightweight synthetic DOM + CSSOM + 2D Canvas harness ---------- */
function createMockEnv() {
  const winListeners = new Map();
  const docListeners = new Map();

  function addListener(map, type, fn) {
    if (!map.has(type)) map.set(type, []);
    map.get(type).push(fn);
  }
  function removeListener(map, type, fn) {
    const list = map.get(type);
    if (!list) return;
    const idx = list.indexOf(fn);
    if (idx >= 0) list.splice(idx, 1);
  }
  function dispatch(map, type, event) {
    const list = (map.get(type) || []).slice();
    for (const fn of list) fn(event);
  }

  class MockClassList {
    constructor(el) {
      this._el = el;
      this._set = new Set();
    }
    _syncFromString(str) {
      this._set = new Set(String(str || '').split(/\s+/).filter(Boolean));
    }
    _toString() {
      return Array.from(this._set).join(' ');
    }
    add(...names) {
      for (const n of names) if (n) this._set.add(n);
    }
    remove(...names) {
      for (const n of names) this._set.delete(n);
    }
    contains(name) {
      return this._set.has(name);
    }
    toggle(name, force) {
      const next = force === undefined ? !this._set.has(name) : !!force;
      if (next) this._set.add(name);
      else this._set.delete(name);
      return next;
    }
  }

  function createMockStyle() {
    const props = new Map();
    return {
      _props: props,
      setProperty(k, v) { props.set(k, String(v)); },
      getPropertyValue(k) { return props.get(k) || ''; },
      removeProperty(k) { props.delete(k); },
    };
  }

  class MockElement {
    constructor(tagName, ownerDocument, ns = null) {
      this.tagName = String(tagName).toUpperCase();
      this.namespaceURI = ns;
      this.ownerDocument = ownerDocument;
      this.children = [];
      this.parentNode = null;
      this.hidden = false;
      this.id = '';
      this.type = '';
      this.textContent = '';
      this.attributes = new Map();
      this._listeners = new Map();
      this.classList = new MockClassList(this);
      this._inlineStyleCalls = 0;
      const self = this;
      this.style = {
        setProperty(k, v) {
          self._inlineStyleCalls += 1;
          self.attributes.set('style', k + ':' + v);
        },
        getPropertyValue() { return ''; },
      };
      this.dataset = new Proxy({}, {
        get(_, prop) {
          const attr = 'data-' + String(prop).replace(/[A-Z]/g, (m) => '-' + m.toLowerCase());
          return self.attributes.get(attr);
        },
        set(_, prop, value) {
          const attr = 'data-' + String(prop).replace(/[A-Z]/g, (m) => '-' + m.toLowerCase());
          self.attributes.set(attr, String(value));
          return true;
        },
        deleteProperty(_, prop) {
          const attr = 'data-' + String(prop).replace(/[A-Z]/g, (m) => '-' + m.toLowerCase());
          self.attributes.delete(attr);
          return true;
        },
      });
      this._rect = { left: 0, top: 0, width: 1280, height: 720, right: 1280, bottom: 720 };
      this._ctx = null;
      this.width = 0;
      this.height = 0;
    }
    get className() { return this.classList._toString(); }
    set className(v) { this.classList._syncFromString(v); }
    setAttribute(k, v) {
      const val = String(v);
      this.attributes.set(k, val);
      if (k === 'id') this.id = val;
      if (k === 'class') this.className = val;
    }
    getAttribute(k) {
      return this.attributes.has(k) ? this.attributes.get(k) : null;
    }
    hasAttribute(k) { return this.attributes.has(k); }
    removeAttribute(k) { this.attributes.delete(k); }
    append(...nodes) {
      for (const n of nodes) {
        if (n == null) continue;
        if (typeof n === 'object') {
          if (n.parentNode) n.remove();
          n.parentNode = this;
          this.children.push(n);
        }
      }
    }
    after(...nodes) {
      if (!this.parentNode) return;
      const idx = this.parentNode.children.indexOf(this);
      if (idx < 0) return;
      let offset = 1;
      for (const n of nodes) {
        if (n.parentNode) n.remove();
        n.parentNode = this;
        this.parentNode.children.splice(idx + offset, 0, n);
        offset += 1;
      }
    }
    replaceChildren(...nodes) {
      for (const c of this.children) c.parentNode = null;
      this.children = [];
      this.append(...nodes);
    }
    remove() {
      if (!this.parentNode) return;
      const idx = this.parentNode.children.indexOf(this);
      if (idx >= 0) this.parentNode.children.splice(idx, 1);
      this.parentNode = null;
    }
    contains(target) {
      if (target === this) return true;
      for (const c of this.children) {
        if (c && typeof c.contains === 'function' && c.contains(target)) return true;
      }
      return false;
    }
    addEventListener(type, fn) { addListener(this._listeners, type, fn); }
    removeEventListener(type, fn) { removeListener(this._listeners, type, fn); }
    click(detail = 1) {
      dispatch(this._listeners, 'click', {
        target: this,
        currentTarget: this,
        detail,
        stopPropagation() {},
        preventDefault() {},
      });
    }
    focus() { this.ownerDocument.activeElement = this; }
    getBoundingClientRect() {
      this._rectCalls = (this._rectCalls || 0) + 1;
      return this._rect;
    }
    getContext(kind, opts) {
      if (kind !== '2d') return null;
      if (!this._ctx) {
        this._ctxOpts = opts;
        const calls = [];
        this._ctx = {
          calls,
          fillStyle: '',
          imageSmoothingEnabled: false,
          imageSmoothingQuality: 'low',
          setTransform(...args) { calls.push({ op: 'setTransform', args }); },
          fillRect(...args) { calls.push({ op: 'fillRect', args }); },
          drawImage(...args) { calls.push({ op: 'drawImage', args }); },
        };
      }
      return this._ctx;
    }
    _matches(selector) {
      const parts = selector.split(',').map((s) => s.trim()).filter(Boolean);
      return parts.some((sel) => {
        if (sel.startsWith('#')) return this.id === sel.slice(1);
        if (sel.startsWith('.')) return this.classList.contains(sel.slice(1));
        const attrMatch = /^\[([^=\]]+)(?:="([^"]*)")?\]$/.exec(sel);
        if (attrMatch) {
          const [, name, val] = attrMatch;
          if (!this.hasAttribute(name)) return false;
          return val === undefined ? true : this.getAttribute(name) === val;
        }
        return this.tagName === sel.toUpperCase();
      });
    }
    querySelectorAll(selector) {
      const out = [];
      const walk = (node) => {
        for (const c of node.children) {
          if (c._matches && c._matches(selector)) out.push(c);
          if (c.children) walk(c);
        }
      };
      walk(this);
      return out;
    }
    querySelector(selector) {
      return this.querySelectorAll(selector)[0] || null;
    }
  }

  const loupeCssRule = { selectorText: '.td-loupe', style: createMockStyle() };
  const doc = {
    hidden: false,
    activeElement: null,
    styleSheets: [{ cssRules: [loupeCssRule] }],
    createElement(tag) { return new MockElement(tag, doc); },
    createElementNS(ns, tag) { return new MockElement(tag, doc, ns); },
    createTextNode(text) { return { nodeType: 3, textContent: String(text) }; },
    addEventListener(type, fn) { addListener(docListeners, type, fn); },
    removeEventListener(type, fn) { removeListener(docListeners, type, fn); },
    dispatch(type, ev) { dispatch(docListeners, type, ev); },
    querySelector(sel) {
      if (sel.includes('styles/loupe.css')) return { sheet: doc.styleSheets[0] };
      return doc.body.querySelector(sel);
    },
    querySelectorAll(sel) { return doc.body.querySelectorAll(sel); },
  };
  doc.body = new MockElement('body', doc);

  let nextRaf = 1;
  const rafQueue = new Map();

  const win = {
    innerWidth: 1280,
    innerHeight: 800,
    devicePixelRatio: 1,
    document: doc,
    _computedStyleCalls: 0,
    getComputedStyle(el) {
      win._computedStyleCalls += 1;
      return { objectFit: el._objectFit || '' };
    },
    addEventListener(type, fn) { addListener(winListeners, type, fn); },
    removeEventListener(type, fn) { removeListener(winListeners, type, fn); },
    dispatch(type, ev) { dispatch(winListeners, type, ev); },
    requestAnimationFrame(fn) {
      const id = nextRaf++;
      rafQueue.set(id, fn);
      return id;
    },
    cancelAnimationFrame(id) { rafQueue.delete(id); },
    pendingRafCount() { return rafQueue.size; },
    flushRaf() {
      const items = Array.from(rafQueue.entries());
      rafQueue.clear();
      for (const [, fn] of items) fn();
    },
  };
  doc.defaultView = win;
  win.window = win;
  win.globalThis = win;

  return { win, doc, loupeCssRule, MockElement };
}

function loadScriptsIntoEnv(env) {
  const ctx = vm.createContext({
    window: env.win,
    document: env.doc,
    getComputedStyle: env.win.getComputedStyle,
    globalThis: env.win,
    console,
    Math,
    Number,
    Object,
    Array,
    Map,
    Set,
    String,
    Boolean,
    Error,
  });
  for (const file of [LOUPE_JS, FILTER_JS]) {
    const src = fs.readFileSync(file, 'utf8');
    const script = new vm.Script(src, { filename: file });
    script.runInContext(ctx);
  }
  return env.win.TD;
}

function plain(value) {
  if (Array.isArray(value)) return Array.from(value, plain);
  if (value && typeof value === 'object') {
    const out = {};
    for (const [k, v] of Object.entries(value)) out[k] = plain(v);
    return out;
  }
  return value;
}

function collectAllElements(rootEl) {
  const out = [];
  const walk = (n) => {
    out.push(n);
    for (const c of n.children || []) walk(c);
  };
  walk(rootEl);
  return out;
}

/* ---------- Test runner ---------- */
const results = [];
function test(name, fn) {
  try {
    fn();
    results.push({ name, ok: true });
  } catch (err) {
    results.push({ name, ok: false, err });
  }
}

/* ---------- 1. Syntax, CSP safety & CSS aesthetic checks ---------- */
test('JS syntax validity & zero innerHTML/emoji hygiene', () => {
  const emojiRe = /\p{Extended_Pictographic}/u;
  for (const file of [LOUPE_JS, FILTER_JS]) {
    const src = fs.readFileSync(file, 'utf8');
    new vm.Script(src, { filename: file });
    assert.equal(/\b(innerHTML|outerHTML|insertAdjacentHTML|document\.write)\b/.test(src), false, file + ' must not inject HTML');
    assert.equal(emojiRe.test(src), false, file + ' must not contain emojis');
  }
  for (const file of [LOUPE_CSS, FILTER_CSS]) {
    const css = fs.readFileSync(file, 'utf8');
    assert.equal(emojiRe.test(css), false, file + ' must not contain emojis');
  }
});

/* ---------- 2. Loupe constants & normalization ---------- */
test('loupe defaults, 3 shapes, 3 sizes, 4 zooms & normalizePrefs', () => {
  const env = createMockEnv();
  const TD = loadScriptsIntoEnv(env);
  const L = TD.loupe;

  assert.ok(L, 'TD.loupe attached');
  assert.deepEqual(plain(L.DEFAULTS), { shape: 'square', size: 'md', zoom: 2.0 });
  assert.deepEqual(plain(L.SHAPES), ['square', 'rounded', 'circle']);
  assert.deepEqual(plain(L.ZOOMS), [1.5, 2.0, 3.0, 4.0]);
  assert.deepEqual(Object.keys(L.SIZES), ['sm', 'md', 'lg']);

  // Verify exact pixel dimensions for all 3 sizes x square/rounded/circle
  assert.deepEqual(plain(L.dimensionsFor('square', 'sm')), { width: 240, height: 150 });
  assert.deepEqual(plain(L.dimensionsFor('rounded', 'sm')), { width: 240, height: 150 });
  assert.deepEqual(plain(L.dimensionsFor('circle', 'sm')), { width: 184, height: 184 });

  assert.deepEqual(plain(L.dimensionsFor('square', 'md')), { width: 304, height: 184 });
  assert.deepEqual(plain(L.dimensionsFor('rounded', 'md')), { width: 304, height: 184 });
  assert.deepEqual(plain(L.dimensionsFor('circle', 'md')), { width: 224, height: 224 });

  assert.deepEqual(plain(L.dimensionsFor('square', 'lg')), { width: 384, height: 232 });
  assert.deepEqual(plain(L.dimensionsFor('rounded', 'lg')), { width: 384, height: 232 });
  assert.deepEqual(plain(L.dimensionsFor('circle', 'lg')), { width: 280, height: 280 });

  // All valid combinations round-trip cleanly
  for (const shape of L.SHAPES) {
    for (const size of Object.keys(L.SIZES)) {
      for (const zoom of L.ZOOMS) {
        assert.deepEqual(plain(L.normalizePrefs({ shape, size, zoom })), { shape, size, zoom });
      }
    }
  }

  // Defensive fallbacks
  assert.deepEqual(plain(L.normalizePrefs(null)), { shape: 'square', size: 'md', zoom: 2.0 });
  assert.deepEqual(plain(L.normalizePrefs(undefined)), { shape: 'square', size: 'md', zoom: 2.0 });
  assert.deepEqual(plain(L.normalizePrefs({ shape: 'hex', size: 'xl', zoom: 9.9 })), { shape: 'square', size: 'md', zoom: 2.0 });
  assert.deepEqual(plain(L.normalizePrefs({ shape: 'circle', size: 'lg', zoom: '3.0' })), { shape: 'circle', size: 'lg', zoom: 3.0 });
  assert.deepEqual(plain(L.normalizePrefs({ zoom: NaN })), { shape: 'square', size: 'md', zoom: 2.0 });
});

/* ---------- 3. Loupe edge-flip placement near all 4 corners ---------- */
test('loupe computePlacement auto-flips without clipping near all 4 corners', () => {
  const env = createMockEnv();
  const L = loadScriptsIntoEnv(env).loupe;
  const viewW = 1280;
  const viewH = 800;
  const topInset = 56;

  // Center: default right & above
  const center = L.computePlacement(640, 400, 304, 184, viewW, viewH, topInset);
  assert.equal(center.flippedX, false);
  assert.equal(center.flippedY, false);
  assert.ok(center.x > 640 && center.y + center.height < 400);

  // Top-left corner: right & flips below topInset
  const tl = L.computePlacement(16, 18, 304, 184, viewW, viewH, topInset);
  assert.equal(tl.flippedX, false);
  assert.equal(tl.flippedY, true);
  assert.ok(tl.x >= 12 && tl.x + tl.width <= viewW - 12);
  assert.ok(tl.y >= topInset && tl.y + tl.height <= viewH - 12);

  // Top-right corner: flips left AND flips below
  const tr = L.computePlacement(1265, 20, 304, 184, viewW, viewH, topInset);
  assert.equal(tr.flippedX, true);
  assert.equal(tr.flippedY, true);
  assert.ok(tr.x >= 12 && tr.x + tr.width <= viewW - 12);
  assert.ok(tr.y >= topInset && tr.y + tr.height <= viewH - 12);
  assert.ok(tr.x + tr.width < 1265);

  // Bottom-left corner: right & stays above
  const bl = L.computePlacement(14, 786, 304, 184, viewW, viewH, topInset);
  assert.equal(bl.flippedX, false);
  assert.equal(bl.flippedY, false);
  assert.ok(bl.x >= 12 && bl.x + bl.width <= viewW - 12);
  assert.ok(bl.y >= topInset && bl.y + bl.height <= viewH - 12);

  // Bottom-right corner: flips left & stays above
  const br = L.computePlacement(1270, 790, 304, 184, viewW, viewH, topInset);
  assert.equal(br.flippedX, true);
  assert.equal(br.flippedY, false);
  assert.ok(br.x >= 12 && br.x + br.width <= viewW - 12);
  assert.ok(br.y >= topInset && br.y + br.height <= viewH - 12);

  // Sweep every shape x size across all 4 extreme corners
  const corners = [[0, 0], [viewW, 0], [0, viewH], [viewW, viewH]];
  for (const shape of L.SHAPES) {
    for (const size of Object.keys(L.SIZES)) {
      const dims = L.dimensionsFor(shape, size);
      for (const [cx, cy] of corners) {
        const p = L.computePlacement(cx, cy, dims.width, dims.height, viewW, viewH, topInset);
        assert.ok(p.x >= 0 && p.x + dims.width <= viewW, `x clipped for ${shape}/${size} at (${cx},${cy})`);
        assert.ok(p.y >= topInset && p.y + dims.height <= viewH, `y clipped for ${shape}/${size} at (${cx},${cy})`);
      }
    }
  }
});

/* ---------- 4. Loupe controller: Alt hold, Alt+Wheel zoom clamp, sampling, isBlocked, blur ---------- */
test('loupe controller Alt hold, Alt+Wheel zoom clamping, drawImage sampling, isBlocked & blur', () => {
  const env = createMockEnv();
  const TD = loadScriptsIntoEnv(env);
  const stage = env.doc.createElement('div');
  env.doc.body.append(stage);

  // 4K source canvas displayed inside 1280x720 with object-fit: contain (scale = 1/3)
  const remoteCanvas = env.doc.createElement('canvas');
  remoteCanvas.width = 3840;
  remoteCanvas.height = 2160;
  remoteCanvas._objectFit = 'contain';
  remoteCanvas._rect = { left: 0, top: 40, width: 1280, height: 720, right: 1280, bottom: 760 };

  let prefs = { shape: 'square', size: 'md', zoom: 2.0 };
  let blocked = false;
  const changes = [];

  const ctrl = TD.loupe.createController({
    stage,
    getActiveCanvas: () => remoteCanvas,
    getPrefs: () => prefs,
    onPrefsChange: (next) => {
      prefs = next;
      changes.push(next.zoom);
    },
    isBlocked: () => blocked,
  });

  // Initially hidden
  assert.equal(ctrl.isActive(), false);
  assert.equal(ctrl.el.hidden, true);
  assert.equal(ctrl.el.dataset.shape, 'square');
  assert.equal(ctrl.el.dataset.size, 'md');
  assert.equal(ctrl.badge.textContent, '2.0×');

  // Track pointer at center of 4K canvas
  env.win.dispatch('pointermove', { clientX: 640, clientY: 400 });

  // Hold Alt -> shows loupe and writes CSSOM vars (zero inline [style]!)
  env.win.dispatch('keydown', { key: 'Alt', ctrlKey: false, metaKey: false, repeat: false, target: remoteCanvas });
  assert.equal(ctrl.isActive(), true);
  assert.equal(ctrl.el.hidden, false);
  assert.equal(ctrl.el._inlineStyleCalls, 0, 'must update CSSStyleRule, not DOM inline style');
  assert.notEqual(env.loupeCssRule.style.getPropertyValue('--td-loupe-x'), '');
  assert.notEqual(env.loupeCssRule.style.getPropertyValue('--td-loupe-y'), '');

  // Verify true 2.0x 4K pixel sampling: (304 / 2.0) / (1/3) = 456, (184 / 2.0) / (1/3) = 276
  const drawCalls = ctrl.canvas.getContext('2d').calls.filter((c) => c.op === 'drawImage');
  assert.ok(drawCalls.length >= 1, 'drawImage should have been called');
  const firstDraw = drawCalls[drawCalls.length - 1].args;
  assert.equal(firstDraw[0], remoteCanvas);
  assert.ok(Math.abs(firstDraw[3] - 456) < 0.01, 'expected 456 source px width at 2.0x, got ' + firstDraw[3]);
  assert.ok(Math.abs(firstDraw[4] - 276) < 0.01, 'expected 276 source px height at 2.0x, got ' + firstDraw[4]);
  assert.equal(firstDraw[7], 304);
  assert.equal(firstDraw[8], 184);

  // Alt + Wheel up steps 2.0 -> 3.0 -> 4.0 and clamps at 4.0
  let prevented = 0;
  const wheel = (deltaY) => env.win.dispatch('wheel', {
    altKey: true,
    deltaY,
    preventDefault() { prevented += 1; },
    stopPropagation() {},
  });
  wheel(-120); // 3.0
  wheel(-120); // 4.0
  wheel(-120); // clamped at 4.0 (no extra change)
  assert.deepEqual(changes, [3.0, 4.0]);
  assert.equal(ctrl.badge.textContent, '4.0×');
  assert.equal(prevented, 3);

  // Verify 4.0x sampling width = (304 / 4.0) / (1/3) = 228
  const zoom4Draw = ctrl.canvas.getContext('2d').calls.filter((c) => c.op === 'drawImage').at(-1).args;
  assert.ok(Math.abs(zoom4Draw[3] - 228) < 0.01, 'expected 228 source px width at 4.0x, got ' + zoom4Draw[3]);

  // Alt + Wheel down steps 4.0 -> 3.0 -> 2.0 -> 1.5 and clamps at 1.5
  wheel(120); // 3.0
  wheel(120); // 2.0
  wheel(120); // 1.5
  wheel(120); // clamped at 1.5
  assert.deepEqual(changes, [3.0, 4.0, 3.0, 2.0, 1.5]);
  assert.equal(ctrl.badge.textContent, '1.5×');

  // Edge sampling near (0, 40) clamps sx/sy >= 0 and shifts destination rect cleanly (coalesced on rAF)
  env.win.dispatch('pointermove', { clientX: 0, clientY: 40 });
  env.win.flushRaf();
  const edgeDraw = ctrl.canvas.getContext('2d').calls.filter((c) => c.op === 'drawImage').at(-1).args;
  assert.equal(edgeDraw[1], 0, 'clamped sx should be 0');
  assert.equal(edgeDraw[2], 0, 'clamped sy should be 0');
  assert.ok(edgeDraw[5] > 0 && edgeDraw[6] > 0, 'destination offset preserves center crosshair alignment');

  // Release Alt -> hides
  env.win.dispatch('keyup', { key: 'Alt' });
  assert.equal(ctrl.isActive(), false);
  assert.equal(ctrl.el.hidden, true);

  // Modifier chords (Ctrl+Alt / Shift+Alt) do not flash loupe; pressing another key cancels temporary Alt hold
  env.win.dispatch('keydown', { key: 'Alt', ctrlKey: true, metaKey: false, shiftKey: false, repeat: false, target: remoteCanvas });
  assert.equal(ctrl.isActive(), false);
  env.win.dispatch('keydown', { key: 'Alt', ctrlKey: false, metaKey: false, shiftKey: true, repeat: false, target: remoteCanvas });
  assert.equal(ctrl.isActive(), false);
  env.win.dispatch('keydown', { key: 'Alt', ctrlKey: false, metaKey: false, shiftKey: false, repeat: false, target: remoteCanvas });
  assert.equal(ctrl.isActive(), true);
  env.win.dispatch('keydown', { key: 'Home', ctrlKey: true, altKey: true, metaKey: false, shiftKey: false, repeat: false, target: remoteCanvas });
  assert.equal(ctrl.isActive(), false);

  // Explicit toggle -> stays active without Alt, hides immediately on isBlocked()
  ctrl.toggle();
  assert.equal(ctrl.isActive(), true);
  assert.equal(ctrl.isPinned(), true);

  blocked = true; // e.g., desktopHeld / privacyPaused / reconnecting
  ctrl.sync();
  assert.equal(ctrl.isActive(), false);
  assert.equal(ctrl.el.hidden, true);
  assert.equal(ctrl.show(), false, 'cannot activate while blocked');

  // Unblock, re-show, verify window blur immediately hides
  blocked = false;
  assert.equal(ctrl.show(), true);
  assert.equal(ctrl.isActive(), true);
  env.win.dispatch('blur', {});
  assert.equal(ctrl.isActive(), false);
  assert.equal(ctrl.el.hidden, true);

  ctrl.destroy();
  assert.equal(stage.children.length, 0);

  // Async onPrefsChange: consecutive Alt+Wheel steps still advance smoothly before getPrefs updates
  const asyncChanges = [];
  const stalePrefs = { shape: 'rounded', size: 'sm', zoom: 2.0 };
  const asyncCtrl = TD.loupe.createController({
    stage,
    getActiveCanvas: () => remoteCanvas,
    getPrefs: () => stalePrefs,
    onPrefsChange: (next) => asyncChanges.push(next.zoom),
  });
  asyncCtrl.show();
  const asyncWheel = (deltaY) => env.win.dispatch('wheel', { altKey: true, deltaY, preventDefault() {}, stopPropagation() {} });
  asyncWheel(-120);
  asyncWheel(-120);
  assert.deepEqual(asyncChanges, [3.0, 4.0]);
  assert.equal(asyncCtrl.badge.textContent, '4.0×');
  asyncCtrl.destroy();

  // Pointer coordinates forwarding to getActiveCanvas(x, y) for split-pane sampling
  const pane1 = env.doc.createElement('canvas');
  pane1.width = 1920; pane1.height = 1080; pane1._objectFit = 'contain';
  pane1._rect = { left: 0, top: 0, width: 638, height: 800, right: 638, bottom: 800 };
  const pane2 = env.doc.createElement('canvas');
  pane2.width = 1920; pane2.height = 1080; pane2._objectFit = 'contain';
  pane2._rect = { left: 642, top: 0, width: 638, height: 800, right: 1280, bottom: 800 };
  const observedCoords = [];
  const splitCtrl = TD.loupe.createController({
    stage,
    getActiveCanvas: (x, y) => {
      observedCoords.push([x, y]);
      if (Number.isFinite(x) && Number.isFinite(y)) {
        if (x >= 0 && x <= 638) return pane1;
        if (x >= 642 && x <= 1280) return pane2;
      }
      return pane2;
    },
  });
  // Before any pointermove: passes (null, null) and falls back to active pane2
  assert.equal(splitCtrl.show(), true);
  assert.deepEqual(observedCoords[0], [null, null]);
  assert.equal(splitCtrl.canvas.getContext('2d').calls.filter((c) => c.op === 'drawImage').at(-1).args[0], pane2);
  // Moving pointer over pane1 forwards (320, 400) on rAF and samples pane1
  env.win.dispatch('pointermove', { clientX: 320, clientY: 400 });
  env.win.flushRaf();
  assert.deepEqual(observedCoords.at(-1), [320, 400]);
  assert.equal(splitCtrl.canvas.getContext('2d').calls.filter((c) => c.op === 'drawImage').at(-1).args[0], pane1);
  // Hiding and re-activating via Alt while cursor remains on pane1 forwards (320, 400) inside activate()
  splitCtrl.hide();
  observedCoords.length = 0;
  env.win.dispatch('keydown', { key: 'Alt', ctrlKey: false, metaKey: false, shiftKey: false, repeat: false, target: pane1 });
  assert.equal(splitCtrl.isActive(), true);
  assert.deepEqual(observedCoords[0], [320, 400]);
  assert.equal(splitCtrl.canvas.getContext('2d').calls.filter((c) => c.op === 'drawImage').at(-1).args[0], pane1);
  splitCtrl.destroy();
});

/* ---------- 4b. Loupe P0 perf: rAF coalescing, notifyFrame, zero idle loop & cached rect/objectFit ---------- */
test('loupe P0 perf: rAF pointermove coalescing, notifyFrame redraw, zero idle loop & cached rect/objectFit', () => {
  const env = createMockEnv();
  const TD = loadScriptsIntoEnv(env);
  const stage = env.doc.createElement('div');
  env.doc.body.append(stage);

  const remoteCanvas = env.doc.createElement('canvas');
  remoteCanvas.width = 3840;
  remoteCanvas.height = 2160;
  remoteCanvas._objectFit = 'contain';
  remoteCanvas._rect = { left: 0, top: 40, width: 1280, height: 720, right: 1280, bottom: 760 };

  const otherCanvas = env.doc.createElement('canvas');
  otherCanvas.width = 1920;
  otherCanvas.height = 1080;

  // 1) Plain canvas mode: objectFit cached across pointermoves, invalidated on sync()
  const ctrl = TD.loupe.createController({
    stage,
    getActiveCanvas: () => remoteCanvas,
  });
  assert.deepEqual(plain(ctrl.canvas._ctxOpts), { alpha: false }, 'loupe canvas context must request { alpha: false }');

  assert.equal(ctrl.show(), true);
  assert.equal(env.win.pendingRafCount(), 0, 'activation must NOT start an infinite 60fps loop');
  assert.equal(env.win._computedStyleCalls, 1, 'initial render reads getComputedStyle once');

  const drawCount = () => ctrl.canvas.getContext('2d').calls.filter((c) => c.op === 'drawImage').length;
  const beforeMoves = drawCount();

  // Burst of 5 raw pointermoves before rAF -> zero synchronous draws, single coalesced rAF
  for (let i = 0; i < 5; i++) {
    env.win.dispatch('pointermove', { clientX: 200 + i * 50, clientY: 300 + i * 20 });
  }
  assert.equal(drawCount(), beforeMoves, 'pointermove must NOT call renderNow() synchronously');
  assert.equal(env.win.pendingRafCount(), 1, 'multiple pointermoves must coalesce into a single rAF');

  env.win.flushRaf();
  assert.equal(drawCount(), beforeMoves + 1, 'flushing rAF executes exactly one coalesced draw');
  assert.equal(env.win.pendingRafCount(), 0, 'flushing rAF must NOT reschedule an idle loop');
  assert.equal(env.win._computedStyleCalls, 1, 'cached objectFit avoids getComputedStyle on hot pointermoves');

  // Another pointermove + flush still avoids getComputedStyle
  env.win.dispatch('pointermove', { clientX: 640, clientY: 400 });
  env.win.flushRaf();
  assert.equal(env.win._computedStyleCalls, 1);

  // sync() clears objectFit cache
  ctrl.sync();
  assert.equal(env.win._computedStyleCalls, 2, 'sync() invalidates objectFit cache');

  // notifyFrame(otherCanvas) is ignored; notifyFrame(remoteCanvas) schedules a single rAF redraw
  const beforeNotify = drawCount();
  ctrl.notifyFrame(otherCanvas);
  assert.equal(env.win.pendingRafCount(), 0, 'unrelated canvas notifyFrame must be ignored');
  ctrl.notifyFrame(remoteCanvas);
  ctrl.notifyFrame(remoteCanvas);
  assert.equal(env.win.pendingRafCount(), 1, 'burst notifyFrame calls coalesce into 1 rAF');
  assert.equal(drawCount(), beforeNotify, 'notifyFrame draws on rAF, not synchronously');
  env.win.flushRaf();
  assert.equal(drawCount(), beforeNotify + 1, 'notifyFrame rAF redraws loupe once');
  assert.equal(env.win.pendingRafCount(), 0, 'idle after notifyFrame flush');

  // notifyFrame() without canvas arg still triggers redraw when active
  ctrl.notifyFrame();
  assert.equal(env.win.pendingRafCount(), 1);
  env.win.flushRaf();
  assert.equal(drawCount(), beforeNotify + 2);
  assert.equal(env.win.pendingRafCount(), 0);
  assert.equal(ctrl.el.getAttribute('style'), null, '.td-loupe must keep zero inline style');
  ctrl.destroy();

  // 2) Descriptor mode ({ canvas, contentRect, objectFit }): zero getBoundingClientRect & zero getComputedStyle
  env.win._computedStyleCalls = 0;
  remoteCanvas._rectCalls = 0;
  const cachedCtrl = TD.loupe.createController({
    stage,
    getActiveCanvas: () => ({
      canvas: remoteCanvas,
      contentRect: { left: 0, top: 40, width: 1280, height: 720 },
      objectFit: 'contain',
    }),
  });
  assert.equal(cachedCtrl.show(), true);
  env.win.dispatch('pointermove', { clientX: 640, clientY: 400 });
  env.win.flushRaf();
  env.win.dispatch('pointermove', { clientX: 700, clientY: 420 });
  env.win.flushRaf();
  assert.equal(env.win._computedStyleCalls, 0, 'descriptor mode must perform zero getComputedStyle calls');
  assert.equal(remoteCanvas._rectCalls, 0, 'descriptor mode with contentRect must perform zero getBoundingClientRect calls');
  assert.equal(cachedCtrl.el.getAttribute('style'), null);
  cachedCtrl.destroy();
});

/* ---------- 5. Launcher filters pure logic: rank, AND-composition, offline->online, isBusy ---------- */
test('launcherFilters TIER_RANK, DEFAULTS, countActive, AND-composition, offline->online & isBusy', () => {
  const env = createMockEnv();
  const LF = loadScriptsIntoEnv(env).launcherFilters;

  assert.ok(LF, 'TD.launcherFilters attached');
  assert.deepEqual(plain(LF.TIER_RANK), { trusted: 3, default: 2, alwaysApprove: 1, blocked: 0 });
  assert.deepEqual(plain(LF.DEFAULTS), { tier: 'all', onlineOnly: false, excludeLocked: false, viewOnlyOnly: false });

  // countActive checks
  assert.equal(LF.countActive(LF.DEFAULTS), 0);
  assert.equal(LF.countActive(null), 0);
  assert.equal(LF.countActive({ tier: 'trusted' }), 1);
  assert.equal(LF.countActive({ tier: 'trusted', onlineOnly: true }), 2);
  assert.equal(LF.countActive({ tier: 'normal', onlineOnly: true, excludeLocked: true }), 3);
  assert.equal(LF.countActive({ tier: 'unblocked', onlineOnly: true, excludeLocked: true, viewOnlyOnly: true }), 4);

  const peers = [
    { peerId: 'office', online: true },
    { peerId: 'ipad', online: true },
    { peerId: 'media', online: false },
    { peerId: 'dev', online: true },
    { peerId: 'study', online: true },
    { peerId: 'parents', online: true },
    { peerId: 'guest', online: true },
    { peerId: 'nas', online: false },
  ];
  const tierMap = {
    office: 'trusted',
    ipad: 'trusted',
    media: 'trusted',
    dev: 'default',
    study: 'default',
    parents: 'alwaysApprove',
    guest: 'blocked',
    nas: 'default',
  };
  const lockedSet = new Set(['study']);
  const viewOnlySet = new Set(['ipad', 'nas']);
  const busySet = new Set();
  const helpers = {
    tierOf: (p) => tierMap[p.peerId] || 'default',
    isLocked: (p) => lockedSet.has(p.peerId),
    isViewOnly: (p) => viewOnlySet.has(p.peerId),
    isBusy: (p) => busySet.has(p.peerId),
  };
  const ids = (list) => list.map((p) => p.peerId);

  // Default filter returns all peers in original order
  assert.deepEqual(ids(LF.filterPeers(peers, LF.DEFAULTS, helpers)),
    ['office', 'ipad', 'media', 'dev', 'study', 'parents', 'guest', 'nas']);

  // Tier thresholds (4-tier rank)
  assert.deepEqual(ids(LF.filterPeers(peers, { tier: 'trusted' }, helpers)), ['office', 'ipad', 'media']);
  assert.deepEqual(ids(LF.filterPeers(peers, { tier: 'normal' }, helpers)), ['office', 'ipad', 'media', 'dev', 'study', 'nas']);
  assert.deepEqual(ids(LF.filterPeers(peers, { tier: 'unblocked' }, helpers)), ['office', 'ipad', 'media', 'dev', 'study', 'parents', 'nas']);

  // AND composition: onlineOnly + trusted
  const filterOnlineTrusted = { tier: 'trusted', onlineOnly: true, excludeLocked: false, viewOnlyOnly: false };
  assert.deepEqual(ids(LF.filterPeers(peers, filterOnlineTrusted, helpers)), ['office', 'ipad']);

  // Real-time offline -> online automatic reappearance (MEDIA-HTPC turns online!)
  peers[2].online = true;
  assert.deepEqual(ids(LF.filterPeers(peers, filterOnlineTrusted, helpers)), ['office', 'ipad', 'media']);
  peers[2].online = false;
  assert.deepEqual(ids(LF.filterPeers(peers, filterOnlineTrusted, helpers)), ['office', 'ipad']);

  // Independent viewOnlyOnly boolean cap composed with trusted + onlineOnly
  assert.deepEqual(ids(LF.filterPeers(peers, { tier: 'trusted', onlineOnly: true, viewOnlyOnly: true }, helpers)), ['ipad']);

  // excludeLocked composed with normal + onlineOnly
  assert.deepEqual(ids(LF.filterPeers(peers, { tier: 'normal', onlineOnly: true, excludeLocked: true }, helpers)), ['office', 'ipad', 'dev']);

  // isBusy preservation: active live/connecting/incoming session NEVER disappears even if blocked/locked/offline/not-viewOnly
  busySet.add('guest'); // blocked & not viewOnly
  busySet.add('nas');   // offline & default tier
  const strictest = { tier: 'trusted', onlineOnly: true, excludeLocked: true, viewOnlyOnly: true };
  assert.deepEqual(ids(LF.filterPeers(peers, strictest, helpers)), ['ipad', 'guest', 'nas']);
});

/* ---------- 6. Launcher filters mount() UI 시안 1 behavior & zero inline style ---------- */
test('launcherFilters mount() 시안 1 popover, 0px hidden strip, per-chip x, clear & Escape', () => {
  const env = createMockEnv();
  const TD = loadScriptsIntoEnv(env);
  const toolsHost = env.doc.createElement('div');
  const findBox = env.doc.createElement('label');
  findBox.className = 'td-find';
  const refreshBtn = env.doc.createElement('button');
  toolsHost.append(findBox, refreshBtn);

  const stripHost = env.doc.createElement('div');
  env.doc.body.append(toolsHost, stripHost);

  let stored = { ...TD.launcherFilters.DEFAULTS };
  const emitted = [];

  const ui = TD.launcherFilters.mount({
    toolsHost,
    stripHost,
    getFilter: () => stored,
    onChange: (next) => {
      stored = next;
      emitted.push(next);
    },
    t: (s) => s,
  });

  // Placed right after .td-find inside toolsHost
  assert.equal(toolsHost.children[1], ui.elements.anchor);

  // When countActive === 0: strip is hidden (0px vertical overhead) and badge is hidden
  assert.equal(ui.elements.strip.hidden, true);
  assert.equal(ui.elements.popover.hidden, true);
  assert.equal(ui.elements.button.getAttribute('aria-expanded'), 'false');
  assert.equal(env.doc.querySelector('#lf-cnt').hidden, true);

  // Open popover
  ui.elements.button.click();
  assert.equal(ui.isOpen(), true);
  assert.equal(ui.elements.popover.hidden, false);
  assert.equal(ui.elements.button.getAttribute('aria-expanded'), 'true');

  // Select tier='trusted' and toggle onlineOnly=true
  const trustedBtn = ui.elements.popover.querySelector('[data-tier="trusted"]');
  const onlineSw = ui.elements.popover.querySelector('#lf-sw-online');
  assert.ok(trustedBtn && onlineSw);
  trustedBtn.click();
  onlineSw.click();

  assert.deepEqual(plain(stored), { tier: 'trusted', onlineOnly: true, excludeLocked: false, viewOnlyOnly: false });
  assert.equal(emitted.length, 2);
  assert.equal(env.doc.querySelector('#lf-cnt').hidden, false);
  assert.equal(env.doc.querySelector('#lf-cnt').textContent, '2');
  assert.equal(ui.elements.strip.hidden, false);
  assert.equal(ui.elements.chips.children.length, 2);
  assert.equal(trustedBtn.getAttribute('aria-pressed'), 'true');
  assert.equal(onlineSw.getAttribute('aria-checked'), 'true');

  // Remove onlineOnly chip individually via keyboard (detail=0) and verify focus moves to remaining chip x
  const rmOnline = ui.elements.chips.querySelector('[data-rm="onlineOnly"]');
  assert.ok(rmOnline);
  rmOnline.click(0);
  assert.deepEqual(plain(stored), { tier: 'trusted', onlineOnly: false, excludeLocked: false, viewOnlyOnly: false });
  assert.equal(env.doc.querySelector('#lf-cnt').textContent, '1');
  assert.equal(ui.elements.chips.children.length, 1);
  assert.equal(env.doc.activeElement, ui.elements.chips.querySelector('.lf-chip-rm'));

  // Escape closes popover and restores focus to trigger button
  env.doc.dispatch('keydown', { key: 'Escape', preventDefault() {}, stopPropagation() {} });
  assert.equal(ui.isOpen(), false);
  assert.equal(ui.elements.popover.hidden, true);
  assert.equal(env.doc.activeElement, ui.elements.button);

  // Outside pointerdown closes open popover
  ui.open();
  assert.equal(ui.isOpen(), true);
  env.doc.dispatch('pointerdown', { target: stripHost });
  assert.equal(ui.isOpen(), false);

  // Near-left viewport alignment flips popover without inline styles
  ui.elements.button._rect = { left: 10, top: 6, width: 70, height: 28, right: 80, bottom: 34 };
  ui.open();
  assert.equal(ui.elements.popover.dataset.align, 'left');
  ui.close();

  // Clear all button resets to defaults and hides strip (back to 0px overhead)
  ui.elements.clearButton.click();
  assert.deepEqual(plain(stored), plain(TD.launcherFilters.DEFAULTS));
  assert.equal(ui.elements.strip.hidden, true);
  assert.equal(env.doc.querySelector('#lf-cnt').hidden, true);

  // Zero inline [style] attributes anywhere in mounted UI
  for (const node of [...collectAllElements(ui.elements.anchor), ...collectAllElements(ui.elements.strip)]) {
    assert.equal(node.hasAttribute('style'), false, 'unexpected inline style on ' + node.tagName);
    assert.equal(node._inlineStyleCalls, 0, 'unexpected style mutation on ' + node.tagName);
  }

  ui.destroy();
  assert.equal(stripHost.children.length, 0);

  // Async onChange rapid clicks: second toggle preserves first optimistic change
  const asyncEmitted = [];
  const staleFilter = { ...TD.launcherFilters.DEFAULTS };
  const asyncUi = TD.launcherFilters.mount({
    toolsHost,
    stripHost,
    getFilter: () => staleFilter,
    onChange: (next) => asyncEmitted.push(plain(next)),
    t: (s) => s,
  });
  asyncUi.elements.popover.querySelector('[data-tier="trusted"]').click();
  asyncUi.elements.popover.querySelector('#lf-sw-online').click();
  assert.deepEqual(asyncEmitted, [
    { tier: 'trusted', onlineOnly: false, excludeLocked: false, viewOnlyOnly: false },
    { tier: 'trusted', onlineOnly: true, excludeLocked: false, viewOnlyOnly: false },
  ]);
  asyncUi.destroy();
});

/* ---------- Report ---------- */
let failed = 0;
for (const r of results) {
  if (r.ok) {
    console.log('PASS:', r.name);
  } else {
    failed += 1;
    console.error('FAIL:', r.name);
    console.error(r.err);
  }
}
console.log(`Summary: ${results.length - failed}/${results.length} passed`);
if (failed > 0) process.exit(1);

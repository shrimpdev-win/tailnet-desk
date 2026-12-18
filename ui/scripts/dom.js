/* DOM 헬퍼 — HTML 문자열 주입 0건 · 인라인 style 0건: createElement + textContent + replaceChildren 만 사용합니다. */
(function () {
  'use strict';
  const TD = (window.TD = window.TD || {});
  TD.safeDisplay = value => String(value ?? '').replace(/[\x00-\x08\x0b\x0c\x0e-\x1f\x7f-\x9f\u061c\u200e\u200f\u202a-\u202e\u2066-\u2069]/g, '');
  const reserved = new Set(['__proto__', 'constructor', 'prototype']);
  TD.parseJSON = raw => JSON.parse(raw, (key, value) => reserved.has(key) ? undefined : value);
  function peerMap(key) {
    try {
      const map = TD.parseJSON(localStorage.getItem(key));
      if (map && typeof map === 'object' && !Array.isArray(map)) return Object.assign(Object.create(null), map);
    } catch { /* Invalid or unavailable storage. */ }
    return Object.create(null);
  }
  TD.peerSetting = (key, peer) => peerMap(key)[peer];
  TD.savePeerSetting = (key, peer, value) => {
    if (!peer || reserved.has(peer)) return;
    const map = peerMap(key);
    map[peer] = value;
    try { localStorage.setItem(key, JSON.stringify(map)); } catch { /* Storage can be disabled. */ }
  };
  // Every toolbar id the preferences may name. 'fileList' and 'help' are legacy ids without a button.
  TD.TOOLBAR_ITEMS = Object.freeze(['split', 'popout', 'move', 'quality', 'displayMode', 'scale', 'clipboard', 'file', 'fileList', 'actions', 'magnet', 'viewOnly', 'hostCurtain', 'fullscreen', 'keyframe', 'sas', 'help']);
  // 'hostCurtain' starts hidden: it only works after the host opts in, and the default toolbar must stay on one row at 720px.
  TD.DEFAULT_HIDDEN = Object.freeze(['scale', 'magnet', 'viewOnly', 'hostCurtain', 'keyframe', 'sas']);
  TD.toolbarHidden = (p) => {
    const list = p && p.hiddenToolbarItems;
    return Array.isArray(list) && (list.length || p.toolbarDefaultsV2) ? list : TD.DEFAULT_HIDDEN;
  };
  const BLOCKED_ATTRS = new Set(['style', 'srcdoc']);

  /** h('button', { class, text, id, type, attrs, data, on, hidden, disabled }, [children]) */
  function h(tag, props, children) {
    const el = document.createElement(tag);
    const p = props || {};
    if (p.class) el.className = p.class;
    if (p.text != null) el.textContent = TD.safeDisplay(p.text);
    if (p.id) el.id = p.id;
    if (p.type) el.type = p.type;
    if (p.attrs) {
      for (const [k, v] of Object.entries(p.attrs)) {
        const kl = k.toLowerCase();
        if (BLOCKED_ATTRS.has(kl) || kl.startsWith('on')) throw new Error('blocked attribute: ' + k);
        if (v === false || v == null) continue;
        el.setAttribute(k, v === true ? '' : ['aria-label', 'data-tip', 'title', 'placeholder'].includes(kl) ? TD.safeDisplay(v) : String(v));
      }
    }
    if (p.data) for (const [k, v] of Object.entries(p.data)) el.dataset[k] = k === 'tip' ? TD.safeDisplay(v) : String(v);
    if (p.on) for (const [k, fn] of Object.entries(p.on)) el.addEventListener(k, fn);
    if (p.hidden) el.hidden = true;
    if (p.disabled) el.disabled = true;
    if (children) appendAll(el, children);
    return el;
  }
  function appendAll(el, children) {
    for (const c of [].concat(children)) {
      if (c == null || c === false) continue;
      el.append(c instanceof Node ? c : document.createTextNode(TD.safeDisplay(c)));
    }
  }
  const $ = (s, r) => (r || document).querySelector(s);
  const $$ = (s, r) => Array.from((r || document).querySelectorAll(s));

  /* 상태 = 점 + 글자 (색 배지 없음). tone: ok · warn · err · vio · info · busy */
  function badge(text, tone, tip) {
    const b = h('span', { class: 'bdg' + (tone ? ' t-' + tone : '') }, [h('span', { class: 'bdg-t', text })]);
    if (tip) { b.dataset.tip = TD.safeDisplay(tip); b.tabIndex = 0; }
    return b;
  }
  function setBadgeText(b, text) {
    const safe = TD.safeDisplay(text);
    const t = b.querySelector('.bdg-t');
    if (t) t.textContent = safe;
    else b.textContent = safe;
  }

  /* 시안 4 아이콘 (assets/icons/<name>.svg 선 + <name>-fill.svg 채움 마스크) */
  function icon(name, sm) { return h('span', { class: 'ico i-' + name + (sm === true ? ' sm' : sm ? ' ' + sm : ''), attrs: { 'aria-hidden': 'true' } }); }
  /* 28×28 고스트 아이콘 버튼: aria-label + 툴팁(data-tip) */
  function ib(name, label, onClick, opts) {
    const o = opts || {};
    const attrs = Object.assign({ 'aria-label': label, 'data-tip': o.tip || label }, o.attrs || {});
    if (o.pressed != null) attrs['aria-pressed'] = String(!!o.pressed);
    return h('button', { class: 'ib' + (o.cls ? ' ' + o.cls : ''), type: 'button', id: o.id, attrs, data: o.data, disabled: o.disabled, on: onClick ? { click: onClick } : null }, [icon(name, o.sm)]);
  }
  function setIcon(btn, name) {
    const i = btn.querySelector('.ico'); if (!i) return;
    const keep = Array.from(i.classList).filter((c) => c === 'ico' || !c.startsWith('i-'));
    i.className = keep.concat(['i-' + name]).join(' ');
  }

  function switchBtn(checked, label, onToggle, opts) {
    const o = opts || {};
    const b = h('button', { class: 'switch', type: 'button', id: o.id, attrs: { role: 'switch', 'aria-checked': String(!!checked), 'aria-label': label }, disabled: o.disabled }, [h('span', { class: 'trk', attrs: { 'aria-hidden': 'true' } })]);
    b.addEventListener('click', () => onToggle(b.getAttribute('aria-checked') !== 'true'));
    return b;
  }

  function seg(label, options, value, onPick) {
    const g = h('div', { class: 'seg', attrs: { role: 'group', 'aria-label': label } });
    for (const o of options) {
      g.append(h('button', { type: 'button', data: { v: o.value }, attrs: { 'aria-pressed': String(o.value === value), 'data-tip': o.tip || null }, on: { click: () => onPick(o.value) } }, [o.icon ? icon(o.icon, true) : null, o.label]));
    }
    return g;
  }

  /* ---------- 글래스 알약 토스트 (v0.3 B1): 하단 가운데 · 같은 (tone, key|msg) 는 1장으로 합치고 ×N 배지 + 타이머 재시작 · 최대 3장
   * 성공 · 정보 4초 / 오류 9초 · 실제 포인터 이동으로 올렸을 때만 멈춤 · #notice 가 보이면 CSS(:has)로 위로 비킴 ---------- */
  let toastBox = null;
  const liveToasts = new Map(); // `${tone}|${key|msg}` → rec
  const MAX_TOASTS = 3;
  const T = (s, v) => (TD.t ? TD.t(s, v) : s);
  function toast(msg, tone, opts) {
    const o = opts || {};
    if (!toastBox || !toastBox.isConnected) {
      toastBox = h('section', { class: 'toasts', attrs: { 'aria-label': T('알림'), 'aria-live': 'polite' } });
      document.body.append(toastBox);
    }
    const kind = ['ok', 'warn', 'err'].includes(tone) ? tone : 'info';
    const key = kind + '|' + (o.key || msg);
    const full = o.ms || (kind === 'err' ? 9000 : 4000);
    const same = liveToasts.get(key);
    // A new undo action must never invoke an earlier operation's callback.
    if (same && (o.action || o.actions)) same.api.close();
    if (same && same.el.isConnected) {
      same.count += 1;
      same.pill.textContent = '×' + same.count;
      same.pill.hidden = false;
      same.msgEl.textContent = TD.safeDisplay(msg);
      same.el.classList.remove('bump'); void same.el.offsetWidth; same.el.classList.add('bump');
      same.restart(full);
      return same.api;
    }
    const glyph = kind === 'ok' ? 'check' : kind === 'info' ? 'info' : 'warn';
    let left = full, at = 0, timer = 0, paused = false;
    const remove = () => { clearTimeout(timer); t.remove(); if (liveToasts.get(key) === rec) liveToasts.delete(key); };
    const run = () => { at = performance.now(); clearTimeout(timer); timer = setTimeout(remove, left); };
    const actions = (o.actions || (o.action ? [o.action] : [])).map(action =>
      h('button', { class: 'btn ghost sm', type: 'button', text: action.label,
        on: { click: () => { remove(); action.run(); } } }));
    const msgEl = h('span', { class: 'toast-message', text: msg });
    const pill = h('span', { class: 'toast-n', hidden: true, attrs: { 'aria-hidden': 'true' } });
    const t = h('div', { class: 'toast ' + kind, attrs: { role: kind === 'err' ? 'alert' : 'status' } }, [
      icon(glyph), msgEl, pill, ...actions, ib('close', T('알림 닫기'), remove, { tip: T('닫기') }),
    ]);
    // 실제로 포인터를 움직여 올렸을 때만 멈춤 (가만히 있던 커서 아래에 새 알림이 떠도 멈추지 않음)
    t.addEventListener('pointermove', (e) => {
      if (paused || (!e.movementX && !e.movementY)) return;
      paused = true; clearTimeout(timer); left = Math.max(1200, left - (performance.now() - at));
    });
    t.addEventListener('pointerleave', () => { if (paused) { paused = false; run(); } });
    t.addEventListener('focusin', () => { if (!paused) { paused = true; clearTimeout(timer); left = Math.max(1200, left - (performance.now() - at)); } });
    t.addEventListener('focusout', () => { if (paused && !t.matches(':hover')) { paused = false; run(); } });
    const rec = { el: t, msgEl, pill, count: 1, restart: (ms) => { left = ms; if (!paused) run(); } };
    rec.api = { el: t, close: remove };
    liveToasts.set(key, rec);
    toastBox.append(t);
    while (toastBox.childElementCount > MAX_TOASTS) {
      const first = toastBox.firstElementChild;
      let closed = false;
      for (const [, v] of liveToasts) {
        if (v.el === first) { v.api.close(); closed = true; break; }
      }
      if (!closed) first.remove();
    }
    run();
    return rec.api;
  }

  /* ---------- 대화상자 = 글래스 시트. 머리글 × 하나 · 포커스 가두기 · Escape = 최상단 한 장 ---------- */
  const stack = [];
  const savedInert = new Map();
  const FOCUSABLE = 'a[href], button:not(:disabled), input:not(:disabled):not([type="hidden"]), select:not(:disabled), textarea:not(:disabled), summary, [tabindex]:not([tabindex="-1"])';
  function modalBackgroundNodes() {
    if (document.body.classList.contains('launcher')) return $$('#main, .td-title > :not(.td-win):not(.td-drag)');
    if (document.body.classList.contains('viewer')) return $$('#stage, #ov, #fcard, #qa-dock, #perf-panel, #card');
    return [];
  }
  function syncModalBackground() {
    if (stack.length > 0) {
      for (const node of modalBackgroundNodes()) {
        if (!savedInert.has(node)) savedInert.set(node, node.inert);
        node.inert = true;
      }
    } else if (savedInert.size > 0) {
      for (const [node, wasInert] of savedInert) {
        if (node.isConnected) node.inert = wasInert;
      }
      savedInert.clear();
    }
    stack.forEach(({ back }, i) => { back.inert = i !== stack.length - 1; });
    if (TD.tooltip) TD.tooltip.hide();
  }
  function dialog(opts) {
    const o = opts || {};
    const titleId = 'dlgT' + Math.random().toString(36).slice(2, 8);
    const size = o.size || (o.class && /\bsettings\b/.test(o.class) ? 'lg' : 'md');
    const box = h('div', { class: 'dlg ' + size + (o.class ? ' ' + o.class : ''), attrs: { role: o.role || 'dialog', 'aria-modal': 'true', 'aria-labelledby': titleId } });
    const xBtn = o.noClose ? null : ib('close', o.closeLabel || T('닫기'), () => close(o.closeReason || 'close'), { cls: 'dlg-x', tip: o.closeTip || T('닫기 · Esc') });
    const head = h('div', { class: 'dlg-h' }, [h('h2', { id: titleId, text: o.title || '' })].concat(o.headExtra || [], xBtn ? [xBtn] : []));
    box.append(head);
    if (o.body) box.append(o.body);
    if (o.foot) box.append(o.foot);
    const back = h('div', { class: 'dlg-back' }, [box]);
    const prev = document.activeElement;
    const entry = { back, close };
    function close(reason) {
      if (!back.isConnected) return;
      if (o.beforeClose && o.beforeClose(reason) === false) return;
      back.remove();
      const i = stack.indexOf(entry);
      if (i >= 0) stack.splice(i, 1);
      syncModalBackground();
      if (o.onClose) o.onClose(reason);
      if (prev && prev.focus && prev.isConnected && !prev.closest('[inert]')) prev.focus();
    }
    if (!o.noBackdropClose) back.addEventListener('mousedown', (e) => { if (e.target === back) close('backdrop'); });
    back.addEventListener('keydown', (e) => {
      if (e.key !== 'Tab') return;
      const f = $$(FOCUSABLE, box).filter((x) => x.getClientRects().length && getComputedStyle(x).visibility !== 'hidden' && x.tabIndex >= 0 && !x.closest('[inert], [hidden]'));
      if (!f.length) { e.preventDefault(); return; }
      const first = f[0], last = f[f.length - 1], cur = document.activeElement;
      if (e.shiftKey && (cur === first || cur === box || !box.contains(cur))) { e.preventDefault(); last.focus(); }
      else if (!e.shiftKey && (cur === last || cur === box || !box.contains(cur))) { e.preventDefault(); first.focus(); }
    });
    stack.push(entry);
    document.body.append(back);
    syncModalBackground();
    const af = o.initialFocus || $('[data-autofocus]', box) || $('.dlg-b button, .dlg-b input, .dlg-f button', box) || xBtn;
    if (af) { af.focus(); requestAnimationFrame(() => { if (back.isConnected && !box.contains(document.activeElement)) af.focus(); }); }
    return { el: box, back, close, titleEl: head.firstElementChild };
  }
  function closeTopDialog() { const e = stack[stack.length - 1]; if (e) { e.close('escape'); return true; } return false; }
  function dialogOpen() { return stack.length > 0; }
  document.addEventListener('keydown', (e) => {
    if (e.key === 'Escape' && stack.length && !e.defaultPrevented) { e.preventDefault(); closeTopDialog(); }
  });

  function params() { return new URLSearchParams(location.search); }

  // A hidden cue has no hit area. Observe motion on the existing canvas instead of
  // reserving an invisible strip that would intercept remote clicks or drags.
  function edgeCue(button, nearby) {
    let timer = 0, visible = false, lastMove = 0;
    const hide = () => {
      if (!visible) return;
      clearTimeout(timer);
      visible = false;
      button.classList.remove('cue-visible');
    };
    const reveal = () => {
      const now = performance.now();
      if (visible && now - lastMove < 150) return;
      lastMove = now;
      if (!visible) button.classList.add('cue-visible');
      visible = true;
      clearTimeout(timer);
      timer = setTimeout(hide, 1000);
    };
    document.addEventListener('pointermove', e => {
      if (!button.hidden && !button.inert && !e.buttons && nearby(e)) reveal();
      else hide();
    }, { capture: true, passive: true });
    document.documentElement.addEventListener('pointerleave', hide);
    window.addEventListener('blur', hide);
    return { reveal, hide };
  }

  Object.assign(TD, { h, $, $$, icon, ib, setIcon, edgeCue, badge, setBadgeText, switchBtn, seg, toast, dialog, closeTopDialog, dialogOpen, params });
})();

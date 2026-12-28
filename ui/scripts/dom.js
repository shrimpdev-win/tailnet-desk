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
  TD.TOOLBAR_ITEMS = Object.freeze(['split', 'popout', 'move', 'quality', 'displayMode', 'scale', 'loupe', 'pointerPing', 'clipboard', 'file', 'fileList', 'actions', 'magnet', 'viewOnly', 'hostCurtain', 'fullscreen', 'keyframe', 'sas', 'help']);
  // 'hostCurtain', 'loupe', and 'pointerPing' start hidden so the default toolbar stays on one row at 720px (all remain reachable from Customize toolbar / Alt-hold).
  TD.DEFAULT_HIDDEN = Object.freeze(['scale', 'loupe', 'pointerPing', 'magnet', 'viewOnly', 'hostCurtain', 'keyframe', 'sas']);
  TD.toolbarHidden = (p) => {
    const list = p && p.hiddenToolbarItems;
    return Array.isArray(list) && (list.length || p.toolbarDefaultsV2) ? list : TD.DEFAULT_HIDDEN;
  };
  /** File size for people. What is not a size counts as 0. */
  TD.fmtSize = (bytes) => {
    const n = Number.isFinite(bytes) && bytes > 0 ? bytes : 0;
    return n >= 1073741824 ? (n / 1073741824).toFixed(1) + ' GB'
      : n >= 1048576 ? (n / 1048576).toFixed(n >= 10485760 ? 0 : 1) + ' MB'
        : n >= 1024 ? Math.max(1, Math.round(n / 1024)) + ' KB'
          : Math.round(n) + ' B';
  };
  // The receiver still has to confirm the save after the last byte arrives.
  // Keep the launcher chip, viewer rows and folded toolbar on the same scale.
  const measurable = (state, sent, total) => state !== 'selecting' && state !== 'hashing' &&
    Number.isFinite(total) && total > 0 && Number.isFinite(sent) && sent >= 0;
  const percent = (sent, total) => Math.min(99, Math.floor(sent * 100 / total));
  function paintTransfer(meta, bar, name, state, sent, total, bps) {
    const pct = measurable(state, sent, total) ? percent(sent, total) : null;
    const amount = pct === null ? '' : pct + '%';
    const confirming = state === 'transferring' && pct !== null && sent >= total;
    let text;
    if (state === 'selecting') text = TD.t('원격 PC에서 선택 중…');
    else if (state === 'hashing') text = TD.t('파일 확인 중…');
    else {
      const detail = confirming ? TD.t('확인 중') : state === 'queued' ? TD.t('대기')
        : bps ? TD.fmtSize(bps) + '/s' : TD.t('처리 중…');
      const prefix = amount || (total === 0 ? TD.fmtSize(0) : '');
      text = prefix ? prefix + ' · ' + detail : detail;
    }
    meta.textContent = text;
    if (pct === null) bar.removeAttribute('value');
    else bar.value = pct;
    bar.setAttribute('aria-label', TD.safeDisplay(name) + ' ' + (confirming || !amount ? text : amount));
  }
  TD.transferProgress = { measurable, percent, paint: paintTransfer };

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
    const entry = { back, close, independent: !!o.independent };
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
  function closeTopDialog() { const e = stack[stack.length - 1]; if (e) { e.close('escape'); return !e.back.isConnected; } return false; }
  /* Closes what was opened from a dialog, the topmost first. An `independent` one (a request from another PC) only
   * happens to lie above it and stays. */
  function closeAbove(dlg, reason) {
    const at = stack.findIndex((e) => e.back === dlg.back);
    if (at < 0) return;
    for (const e of stack.slice(at + 1).reverse()) if (!e.independent) e.close(reason);
  }
  function dialogOpen() { return stack.length > 0; }
  document.addEventListener('keydown', (e) => {
    if (e.key === 'Escape' && stack.length && !e.defaultPrevented) { e.preventDefault(); closeTopDialog(); }
  });

  /* 빠진 모듈을 다시 불러옴. 한 번 못 불러왔다고 그 화면을 끝까지 못 쓰게 되거나, 확인 없이 지나가지 않게 함 */
  const MODULE_FILES = { settingsAccess: 'settings-access', authModals: 'auth-modals', securityRecords: 'security-records' };
  const moduleLoads = new Map();
  function needModule(name) {
    if (TD[name]) return Promise.resolve(TD[name]);
    if (!moduleLoads.has(name)) {
      moduleLoads.set(name, new Promise((resolve, reject) => {
        const script = document.createElement('script');
        const done = () => {
          script.remove();
          moduleLoads.delete(name);
          if (TD[name]) resolve(TD[name]);
          else reject(new Error('앱 화면의 일부를 불러오지 못했습니다 · 다시 시도하거나 앱을 다시 시작하세요'));
        };
        script.addEventListener('load', done);
        script.addEventListener('error', done);
        script.src = 'scripts/' + MODULE_FILES[name] + '.js';
        document.head.append(script);
      }));
    }
    return moduleLoads.get(name);
  }

  function params() { return new URLSearchParams(location.search); }

  // A hidden cue has no hit area. Observe motion on the existing canvas instead of
  // reserving an invisible strip that would intercept remote clicks or drags.
  function edgeCue(button, nearby) {
    let timer = 0, visible = false, lastMove = 0;
    const controller = new AbortController();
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
    }, { capture: true, passive: true, signal: controller.signal });
    document.documentElement.addEventListener('pointerleave', hide, { signal: controller.signal });
    window.addEventListener('blur', hide, { signal: controller.signal });
    const destroy = () => { hide(); controller.abort(); };
    return { reveal, hide, destroy };
  }

  // Render time in the local time zone with the app's active language.
  const deviceTime = (until) => {
    const date = new Date(until * 1000);
    const minutes = Math.ceil((date.getTime() - Date.now()) / 60000);
    if (!Number.isFinite(minutes) || minutes <= 0) return TD.t('만료됨');
    const time = new Intl.DateTimeFormat(TD.i18n.lang, { month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit' }).format(date);
    const left = minutes < 60 ? TD.t('{m}분 남음', { m: minutes }) : TD.t('{h}시간 {m}분 남음', { h: Math.floor(minutes / 60), m: minutes % 60 });
    return left + ' · ' + TD.t('{time} 만료', { time });
  };
  const deviceScope = (viewOnly) => viewOnly ? TD.t('보기 전용') : TD.t('원격 제어');
  // The same groups as the native first-contact prompt, so two PCs can be compared by eye.
  const fpGroups = (fp) => String(fp || '').replace(/[^0-9a-fA-F]/g, '').toUpperCase().match(/.{1,4}/g) || [];

  Object.assign(TD, { deviceTime, deviceScope, fpGroups, h, $, $$, icon, ib, setIcon, edgeCue, badge, setBadgeText, switchBtn, seg, toast, dialog, closeTopDialog, closeAbove, dialogOpen, needModule, params });
})();

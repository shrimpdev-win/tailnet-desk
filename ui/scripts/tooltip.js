/* 결정론적 툴팁 — 외부 base.css 의 #td-tip CSSStyleRule 에 좌표(--tip-x/--tip-y)만 씁니다.
 * DOM 요소에는 style 속성이 생기지 않습니다(런타임 [style] 0). 400ms 첫 대기 · 닫힌 뒤 500ms 안의 이웃은 60ms.
 * 경계 8px · 간격 7px · 막히면 반대편 · 두 축 clamp. 포커스는 :focus-visible 일 때만. 양 창 공용. */
(() => {
  'use strict';
  const TD = window.TD;
  const link = document.querySelector('link[rel="stylesheet"][href$="styles/base.css"]');
  let tip = null;
  try {
    tip = Array.from((link && link.sheet && link.sheet.cssRules) || []).find((r) => r.selectorText === '#td-tip') || null;
  } catch (err) { console.error(err); }
  if (!tip) { console.error('Missing #td-tip rule in styles/base.css'); TD.tooltip = { hide() {} }; return; }

  const node = TD.h('div', { id: 'td-tip', attrs: { role: 'tooltip' } });
  document.body.append(node);
  const EDGE = 8, GAP = 7, FIRST = 400, NEXT = 60, WARM = 500;
  const safe = (v) => (TD.safeDisplay ? TD.safeDisplay(v) : String(v ?? ''));
  const opposite = { top: 'bottom', bottom: 'top', left: 'right', right: 'left' };
  const clamp = (p, max) => Math.max(EDGE, Math.min(Math.round(p), max - EDGE));
  let active = null, last = null, lastHide = -Infinity, timer = 0, watchTimer = 0;

  function place(target) {
    const r = target.getBoundingClientRect();
    const vw = window.innerWidth, vh = window.innerHeight;
    const box = node.getBoundingClientRect();
    const w = Math.max(node.offsetWidth, Math.ceil(box.width));
    const ht = Math.max(node.offsetHeight, Math.ceil(box.height));
    if (!w || !ht || w > vw - 2 * EDGE || ht > vh - 2 * EDGE) return false;
    const pref = target.dataset.tipPos || target.dataset.tipSide || 'bottom';
    let side = Object.prototype.hasOwnProperty.call(opposite, pref) ? pref : 'bottom';
    const free = { top: r.top, bottom: vh - r.bottom, left: r.left, right: vw - r.right };
    const vertical = side === 'top' || side === 'bottom';
    const need = EDGE + GAP + (vertical ? ht : w);
    const other = opposite[side];
    if (free[side] < need && free[other] > free[side]) side = other;
    let x = r.left + (r.width - w) / 2, y = r.top + (r.height - ht) / 2;
    if (vertical) y = side === 'top' ? r.top - GAP - ht : r.bottom + GAP;
    else x = side === 'left' ? r.left - GAP - w : r.right + GAP;
    x = clamp(x, vw - w);
    y = clamp(y, vh - ht);
    tip.style.setProperty('--tip-x', x + 'px');
    tip.style.setProperty('--tip-y', y + 'px');
    node.dataset.side = side;
    return true;
  }
  function describe(el, on) {
    const ids = (el.getAttribute('aria-describedby') || '').split(/\s+/).filter((id) => id && id !== node.id);
    if (on) ids.push(node.id);
    if (ids.length) el.setAttribute('aria-describedby', ids.join(' '));
    else el.removeAttribute('aria-describedby');
  }
  function hide() {
    clearTimeout(timer);
    timer = 0;
    if (watchTimer) { clearInterval(watchTimer); watchTimer = 0; }
    if (active && node.classList.contains('is-open')) {
      lastHide = performance.now();
      last = active;
      describe(active, false);
    }
    active = null;
    node.classList.remove('is-open');
    node.textContent = '';
    tip.style.setProperty('--tip-x', '-9999px');
    tip.style.setProperty('--tip-y', '-9999px');
  }
  function watch() {
    if (!active || !active.isConnected || safe(active.dataset.tip) !== node.textContent || active.closest('[inert]') || !active.getClientRects().length) hide();
  }
  /* A tip that only repeats fully visible text adds nothing. It still appears when that text is cut off. */
  const squash = (v) => safe(v).replace(/[\s·]+/g, '');
  const clipped = (el) => [el, el.closest('.ell'), ...el.querySelectorAll('.ell')].some((n) => n && (n.scrollWidth > n.clientWidth + 1
    || (n.scrollHeight > n.clientHeight + 1 && getComputedStyle(n).webkitLineClamp !== 'none')));
  function shown(el) {
    const copy = el.cloneNode(true);
    for (const n of copy.querySelectorAll('.sr-only, .td-sr, [hidden]')) n.remove();
    return copy.textContent;
  }
  const redundant = (el, text) => squash(shown(el)).includes(squash(text)) && !clipped(el);
  function schedule(el) {
    if (el === active) return;
    hide();
    if (!el || !el.dataset.tip || el.closest('[inert]')) return;
    active = el;
    const warm = last !== el && performance.now() - lastHide < WARM;
    timer = setTimeout(() => {
      if (active !== el) return;
      if (!el.isConnected || !el.getClientRects().length || !el.dataset.tip || el.closest('[inert]')) { hide(); return; }
      const text = safe(el.dataset.tip);
      if (!text || redundant(el, text)) { hide(); return; }
      node.textContent = text;
      node.classList.toggle('one', el.hasAttribute('data-tip-one'));
      if (!place(el)) { hide(); return; }
      node.classList.add('is-open');
      describe(el, true);
      if (watchTimer) clearInterval(watchTimer);
      watchTimer = setInterval(watch, 300);
    }, warm ? NEXT : FIRST);
  }
  const find = (obj) => (obj instanceof Element ? obj.closest('[data-tip]') : null);
  document.addEventListener('pointerover', (e) => { if (e.pointerType !== 'touch') schedule(find(e.target)); }, true);
  document.addEventListener('pointerout', (e) => { if (active && find(e.target) === active && find(e.relatedTarget) !== active) hide(); }, true);
  document.addEventListener('focusin', (e) => { if (e.target instanceof Element && e.target.matches(':focus-visible')) schedule(find(e.target)); }, true);
  document.addEventListener('focusout', (e) => { if (find(e.target) === active) hide(); }, true);
  document.addEventListener('keydown', (e) => {
    if (e.key !== 'Escape' || !active) return;
    if (node.classList.contains('is-open')) { e.preventDefault(); e.stopPropagation(); }
    hide();
  }, true);
  for (const name of ['pointerdown', 'scroll']) document.addEventListener(name, hide, true);
  for (const name of ['resize', 'blur', 'pagehide']) window.addEventListener(name, hide);
  document.addEventListener('visibilitychange', () => { if (document.hidden) hide(); });
  TD.tooltip = { hide, get open() { return node.classList.contains('is-open'); }, node };
})();

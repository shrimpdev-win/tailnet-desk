/* Floating viewer controls. Keep one copy of the live latency and FPS nodes. */
(() => {
  'use strict';
  const TD = window.TD;
  const { $, $$, h, t, ib, icon } = TD;
  const key = 'td.viewerTools', edge = 8;
  const clamp = (value, min, max) => Math.max(min, Math.min(value, max));
  function point(value) {
    if (!value || !Number.isFinite(value.x) || !Number.isFinite(value.y)) return null;
    const position = { x: clamp(value.x, 0, 1), y: clamp(value.y, 0, 1) };
    if (Number.isFinite(value.align)) position.align = clamp(value.align, 0, 1);
    return position;
  }
  function create({ toggle, open, reveal, closePop, focus, canDrag, prepare }) {
    const ov = $('#ov'), tb = $('#tb'), handle = $('#handle'), chip = $('#chip');
    const ms = $('#c-ms'), fps = $('#c-fps'), separator = ms.nextElementSibling;
    const rules = Array.from($('link[href$="styles/viewer-tools.css"]').sheet.cssRules);
    const barStyle = rules.find(r => r.selectorText === '#ov.tools').style;
    const perfStyle = rules.find(r => r.selectorText === '#perf-panel').style;
    let peer, pinned = false, detached = false, drag = null, skipClick = false;
    let options, perfSwitch, reset;
    const positions = { bar: null, perf: null };
    function store(patch) {
      if (peer) TD.savePeerSetting(key, peer, { ...TD.peerSetting(key, peer), ...patch });
    }
    const pin = ib('pin', t('툴바 고정'), () => {
      pinned = !pinned;
      if (pinned) reveal();
      store({ pinned });
      refresh();
    }, { id: 'b-pin' });
    const detach = ib('activity', t('성능 정보 분리'), e => {
      setDetached(true);
      if (!e.detail) grip.focus();
      else focus();
    }, { id: 'b-perf', sm: true });
    const grip = ib('grip', t('성능 정보 이동'), () => grip.focus(), { id: 'perf-grip', sm: true });
    const close = ib('close', t('성능 정보를 툴바에 합치기'), () => {
      setDetached(false);
      if (open()) detach.focus();
      else focus();
    }, { id: 'perf-close', sm: true });
    const values = h('span', { class: 'perf-values' });
    const panel = h('section', { id: 'perf-panel', hidden: true, attrs: { role: 'group' } }, [grip, values, close]);
    chip.prepend(icon('grip', true));
    chip.after(detach);
    $('#b-custom').before(pin);
    document.body.append(panel);
    // The label now depends on whether the toolbar is open.
    handle.removeAttribute('data-i18n-attr');
    handle.setAttribute('aria-keyshortcuts', 'Control+Alt+Home');
    ov.classList.add('tools');

    function setDetached(next, persist = true) {
      if (detached !== next) {
        detached = next;
        (detached ? values : chip).append(ms, separator, fps);
        panel.hidden = !detached;
        detach.hidden = $('.c-sep-ms', chip).hidden = detached;
        if (persist) store({ detached });
      }
      refresh();
    }

    // Positions describe the full travel of the handle and panel, independently
    // of toolbar width. A wide toolbar stops at the edge before its handle does.
    function travel(kind) {
      const bar = kind === 'bar';
      const target = bar ? handle : panel;
      const minY = bar ? 0 : edge;
      const rect = target.getBoundingClientRect();
      const w = Math.max(0, innerWidth - rect.width - edge * 2);
      const h = Math.max(0, innerHeight - rect.height - (bar ? tb.offsetHeight : 0) - minY - edge);
      const yDefault = handle.offsetHeight + tb.offsetHeight + edge;
      const { x, y, align = .5 } = positions[kind] || (bar ? { x: .5, y: 0 } : { x: 1, y: Math.min(1, yDefault / (h || 1)) });
      return { w, h, left: Math.min(w, Math.round(x * w)), top: Math.min(h, Math.round(y * h)), minY, align };
    }
    function px(style, name, value) {
      const property = '--vt-' + name, val = value + 'px';
      if (style.getPropertyValue(property) !== val) style.setProperty(property, val);
    }
    function place() {
      const bar = travel('bar');
      const { width, height } = tb.getBoundingClientRect();
      const x = bar.left + edge;
      const top = bar.top + handle.offsetHeight;
      const left = clamp(x + bar.align * (handle.offsetWidth - width), edge, innerWidth - width - edge);
      px(barStyle, 'left', left);
      px(barStyle, 'top', top);
      px(barStyle, 'handle', x - left);
      ov.classList.toggle('moved', !!positions.bar);
      if (detached) {
        const p = travel('perf');
        px(perfStyle, 'left', p.left + edge);
        px(perfStyle, 'top', p.top + p.minY);
      }
      const pop = $('.pop:not([hidden])', ov);
      if (!pop) return;
      const button = $('[aria-controls="' + pop.id + '"]', tb);
      const r = button?.getBoundingClientRect();
      const center = r ? r.left + r.width / 2 : left + width / 2;
      const w = pop.getBoundingClientRect().width;
      const above = bar.top - edge - 6, below = innerHeight - top - height - edge - 6;
      ov.classList.toggle('above', above > below);
      px(barStyle, 'pop-x', clamp(center - w / 2, edge, innerWidth - w - edge) - left);
      px(barStyle, 'pop-height', Math.max(48, above, below));
    }

    function shift(kind, origin, dx, dy) {
      const x = origin.w ? clamp((origin.left + dx) / origin.w, 0, 1) : 0;
      const y = origin.h ? clamp((origin.top + dy) / origin.h, 0, 1) : 0;
      positions[kind] = kind === 'bar' ? { x, y, align: origin.align } : { x, y };
      place();
    }
    function start(target, kind, e) {
      if (kind === 'perf') e.stopPropagation();
      if (e.button || !e.isPrimary || close.contains(e.target) || drag) return;
      skipClick = false;
      if (!canDrag()) return;
      e.preventDefault();
      if (grip.contains(e.target)) grip.focus({ preventScroll: true });
      target.setPointerCapture(e.pointerId);
      const origin = travel(kind);
      if (target === chip) {
        // Pulling a toolbar away from an edge should move it immediately,
        // even if its handle is parked at the far end of the bar.
        const rect = tb.getBoundingClientRect();
        origin.align = clamp((handle.getBoundingClientRect().left - rect.left) / Math.max(1, rect.width - handle.offsetWidth), 0, 1);
      }
      drag = { target, kind, pointer: e.pointerId, x: e.clientX, y: e.clientY, previous: positions[kind],
        origin, moved: false, cancelled: false };
    }
    function update(e) {
      if (!drag || drag.pointer !== e.pointerId) return;
      e.stopPropagation();
      if (drag.cancelled) return;
      const dx = e.clientX - drag.x, dy = e.clientY - drag.y;
      if (!drag.moved) {
        if (Math.hypot(dx, dy) < 4) return;
        drag.moved = true;
        drag.target.classList.add('moving');
        TD.tooltip.hide();
        prepare();
        closePop();
      }
      shift(drag.kind, drag.origin, dx, dy);
    }
    function cancel() {
      if (!drag) return;
      drag.cancelled = true;
      positions[drag.kind] = drag.previous;
      drag.target.classList.remove('moving');
      place();
    }
    function finish(e, commit) {
      if (!drag || (e && drag.pointer !== e.pointerId)) return;
      if (commit) update(e);
      else cancel();
      const { kind, target, pointer, moved, cancelled } = drag;
      drag = null;
      skipClick = moved || cancelled;
      target.classList.remove('moving');
      if (target.hasPointerCapture(pointer)) target.releasePointerCapture(pointer);
      if (moved && !cancelled) store({ [kind]: positions[kind] });
      refresh();
    }
    for (const [target, kind] of [[handle, 'bar'], [chip, 'bar'], [panel, 'perf']]) {
      target.addEventListener('pointerdown', e => start(target, kind, e));
      target.addEventListener('lostpointercapture', e => finish(e, false));
    }
    window.addEventListener('pointermove', update, true);
    window.addEventListener('pointerup', e => finish(e, true), true);
    window.addEventListener('pointercancel', e => finish(e, false), true);
    window.addEventListener('blur', () => finish(null, false));
    document.addEventListener('visibilitychange', () => { if (document.hidden) finish(null, false); });
    window.addEventListener('keydown', e => {
      if (!drag) return;
      e.preventDefault();
      e.stopImmediatePropagation();
      // Keep capture until release so a cancelled gesture cannot click the canvas.
      if (e.key === 'Escape') cancel();
    }, true);
    handle.addEventListener('click', e => {
      if (!e.detail || !skipClick) toggle(e.detail === 0);
    });
    const directions = { ArrowUp: [0, -1], ArrowDown: [0, 1], ArrowLeft: [-1, 0], ArrowRight: [1, 0] };
    for (const [target, kind] of [[handle, 'bar'], [grip, 'perf']]) {
      target.addEventListener('keydown', e => {
        if (!Object.hasOwn(directions, e.key) || e.altKey || e.ctrlKey || e.metaKey || !canDrag()) return;
        e.preventDefault(); e.stopPropagation();
        const [x, y] = directions[e.key], step = e.shiftKey ? 32 : 8;
        closePop();
        shift(kind, travel(kind), x * step, y * step);
        store({ [kind]: positions[kind] });
        refresh();
      });
    }

    function label(el, text, tip = text) {
      el.setAttribute('aria-label', text);
      el.dataset.tip = tip;
    }
    function refresh() {
      const hint = t('드래그하거나 방향키로 이동');
      const handleLabel = t(open() ? '툴바 접기' : '툴바 펼치기') + ' (Ctrl+Alt+Home)';
      label(handle, handleLabel, handleLabel + ' · ' + hint);
      handle.setAttribute('aria-description', hint);
      label(pin, t(pinned ? '툴바 고정 해제' : '툴바 고정'));
      pin.setAttribute('aria-pressed', String(pinned));
      label(detach, t('성능 정보 분리'));
      panel.setAttribute('aria-label', t('성능 정보'));
      label(grip, t('성능 정보 이동'), t('성능 정보 이동') + ' · ' + hint);
      grip.setAttribute('aria-description', hint);
      label(close, t('성능 정보를 툴바에 합치기'));
      if (options) {
        perfSwitch.setAttribute('aria-checked', String(detached));
        reset.disabled = !positions.bar && !positions.perf;
      }
      place();
    }

    function settings(cpop) {
      if (!options) {
        perfSwitch = TD.switchBtn(detached, t('성능 정보 분리'), setDetached, { id: 'custom-perf' });
        reset = h('button', { class: 'btn ghost sm', id: 'custom-reset-position', type: 'button',
          on: { click: () => {
            positions.bar = positions.perf = null;
            store(positions);
            perfSwitch.focus({ preventScroll: true });
            refresh();
          } } }, [icon('sync', true), h('span')]);
        options = h('div', { class: 'vt-options' }, [h('div', {}, [h('strong'), perfSwitch]), reset]);
        $('.cp-mode', cpop).after(options);
      }
      $('#click-only-desc', cpop).textContent = t('마우스를 올려도 열리지 않고 막대를 눌러야 열립니다');
      $('strong', options).textContent = t('성능 정보 분리');
      perfSwitch.setAttribute('aria-label', t('성능 정보 분리'));
      $('span:last-child', reset).textContent = t('툴바와 성능 정보 위치 복원');
      refresh();
    }

    function connect(peerId) {
      finish(null, false);
      peer = peerId;
      const saved = TD.peerSetting(key, peer) || {};
      pinned = saved.pinned === true;
      positions.bar = point(saved.bar);
      positions.perf = point(saved.perf);
      setDetached(saved.detached === true, false);
      if (pinned) reveal();
    }
    const observer = new ResizeObserver(place);
    for (const el of [tb, panel, ...$$('.pop', ov)]) observer.observe(el);
    window.addEventListener('resize', place);
    refresh();
    return { connect, pinned: () => pinned, dragging: () => !!drag, nearTop: () => !positions.bar, settings, refresh };
  }
  window.TD.viewerTools = { create };
})();

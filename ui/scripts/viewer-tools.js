/* Floating viewer controls. Keep one copy of the live latency and FPS nodes. */
(() => {
  'use strict';
  const TD = window.TD;
  const { $, $$, h, t, ib, icon } = TD;
  const key = 'td.viewerTools', edge = 8;
  const clamp = (value, min, max) => Math.max(min, Math.min(value, max));
  function point(value) {
    if (!value || !Number.isFinite(value.x) || !Number.isFinite(value.y)) return null;
    return { x: clamp(value.x, 0, 1), y: clamp(value.y, 0, 1) };
  }
  function create({ toggle, open, reveal, closePop, focus, canDrag, prepare }) {
    const ov = $('#ov'), tb = $('#tb'), handle = $('#handle'), chip = $('#chip');
    const ms = $('#c-ms'), fps = $('#c-fps'), separator = ms.nextElementSibling;
    let rules = [];
    try {
      const link = $('link[href$="styles/viewer-tools.css"]');
      rules = Array.from((link && link.sheet && link.sheet.cssRules) || []);
    } catch (err) { console.warn(err); }
    const styleFor = (selector, fallbackEl) => rules.find(r => r.selectorText === selector)?.style || fallbackEl.style;
    const barStyle = styleFor('#ov.tools', ov);
    let editingCenter;
    let peer, pinned = false, detached = false, drag = null, skipClick = false;
    const glassStyle = styleFor('body.viewer', document.body);
    let options, perfSwitch, reset;
    const sliders = new Map();
    let level = 32;
    let toolbarKey = 'Ctrl+Alt+Home';
    const positions = { bar: null, perf: null };
    function store(patch) {
      if (peer) TD.savePeerSetting(key, peer, { ...TD.peerSetting(key, peer), ...patch });
    }
    const collapse = h('button', { type: 'button', id: 'b-collapse', class: 'ib', attrs: {
      'aria-controls': 'tb',
    }, on: { click: e => toggle(!e.detail) } });
    const pin = ib('pin', t('툴바 고정'), () => {
      pinned = !pinned;
      if (pinned) reveal();
      store({ pinned });
      refresh();
    }, { id: 'b-pin' });
    const detach = ib('activity', t('성능 정보 분리'), e => {
      setDetached(true);
      if (!e.detail) values.focus();
      else focus();
    }, { id: 'b-perf', sm: true });
    const close = ib('close', t('성능 정보를 툴바에 합치기'), () => {
      setDetached(false);
      if (open()) detach.focus();
      else focus();
    }, { id: 'perf-close', sm: true });
    const values = h('span', { class: 'perf-values', attrs: { role: 'group', tabindex: '0' } });
    const panel = h('section', { id: 'perf-panel', hidden: true, attrs: { role: 'group' } }, [values, close]);
    const perfStyle = styleFor('#perf-panel', panel);
    chip.before(collapse);
    chip.after(detach);
    $('#b-custom').before(pin);
    document.body.append(panel);
    // The label now depends on whether the toolbar is open.
    handle.removeAttribute('data-i18n-attr');
    ov.classList.add('tools');
    let cueX = 0, cueY = 0;
    const cue = TD.edgeCue(handle, e => Math.abs(e.clientX - cueX) <= 140 && Math.abs(e.clientY - cueY) <= 56 && canDrag());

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

    // Persist each surface's normalized travel. Hidden controls never reserve space.
    function travel(kind, target = kind === 'perf' ? panel : tb) {
      const box = target === handle ? { width: handle.offsetWidth, height: handle.offsetHeight } : target.getBoundingClientRect();
      const w = Math.max(0, innerWidth - box.width);
      const h = Math.max(0, innerHeight - box.height);
      const saved = positions[kind];
      const left = saved ? saved.x * w : kind === 'bar' ? Math.round(w / 2) : Math.max(0, w - edge);
      const top = saved ? saved.y * h : Math.min(h, target === handle ? 0 : kind === 'bar' ? edge : tb.offsetHeight + 2 * edge);
      return { w, h, left, top, box };
    }
    function px(style, name, value) {
      const property = '--vt-' + name, val = value + 'px';
      if (style.getPropertyValue(property) !== val) style.setProperty(property, val);
    }
    let placementFrame = 0;
    function place() {
      if (placementFrame) cancelAnimationFrame(placementFrame);
      placementFrame = 0;
      // Measure all surfaces before changing any position or style.
      const { left, top, box } = travel('bar');
      const thumb = travel('bar', handle);
      cueX = thumb.left + thumb.box.width / 2;
      cueY = thumb.top + thumb.box.height / 2;
      const p = detached && travel('perf');
      const closeLeft = p && p.w - p.left < close.offsetWidth + 4;
      const pop = $('.pop:not([hidden])', ov);
      if (pop?.id !== 'cpop') editingCenter = null;
      let center, w;
      if (pop) {
        const button = $('[aria-controls="' + pop.id + '"]:not([hidden])', tb) || $('#b-custom');
        const r = button.getBoundingClientRect();
        center = left + (r.left - box.left) + r.width / 2;
        // Keep the visibility column stable as buttons appear or disappear.
        if (pop.id === 'cpop') editingCenter ??= center;
        w = pop.getBoundingClientRect().width;
      }
      const savedBar = positions.bar;
      handle.dataset.dock = !savedBar || savedBar.y <= 0.01 ? 'top'
        : savedBar.y >= 0.99 ? 'bottom'
        : savedBar.x <= 0.01 ? 'left'
        : savedBar.x >= 0.99 ? 'right'
        : 'float';
      px(barStyle, 'left', left);
      px(barStyle, 'top', top);
      px(barStyle, 'handle', thumb.left - left);
      px(barStyle, 'handle-y', thumb.top - top);
      if (p) {
        px(perfStyle, 'left', p.left);
        px(perfStyle, 'top', p.top);
        panel.classList.toggle('close-left', closeLeft);
      }
      if (!pop) return;
      const above = top - edge - 6, below = innerHeight - top - box.height - edge - 6;
      ov.classList.toggle('above', above > below);
      px(barStyle, 'pop-x', clamp((editingCenter ?? center) - w / 2, edge, innerWidth - w - edge) - left);
      px(barStyle, 'pop-height', Math.max(48, above, below));
    }

    function shift(kind, origin, dx, dy) {
      const x = origin.w ? clamp((origin.left + dx) / origin.w, 0, 1) : 0;
      const y = origin.h ? clamp((origin.top + dy) / origin.h, 0, 1) : 0;
      positions[kind] = { x, y };
      if (drag && !placementFrame) placementFrame = requestAnimationFrame(place);
    }
    function start(target, kind, e) {
      if (kind === 'perf') e.stopPropagation();
      if (target === tb && e.target.closest('button, input, #mseg')) return;
      if (e.button || !e.isPrimary || close.contains(e.target) || drag) return;
      skipClick = false;
      if (!canDrag()) return;
      e.preventDefault();
      target.setPointerCapture(e.pointerId);
      const origin = travel(kind, target);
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
      if (target === panel && !moved && !cancelled) values.focus({ preventScroll: true });
      refresh();
    }
    for (const [target, kind] of [[handle, 'bar'], [tb, 'bar'], [panel, 'perf']]) {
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
    for (const [target, kind] of [[handle, 'bar'], [chip, 'bar'], [values, 'perf']]) {
      target.addEventListener('keydown', e => {
        if (!Object.hasOwn(directions, e.key) || e.altKey || e.ctrlKey || e.metaKey || !canDrag()) return;
        e.preventDefault(); e.stopPropagation();
        const [x, y] = directions[e.key], step = e.shiftKey ? 32 : 8;
        closePop();
        shift(kind, travel(kind, target === chip ? tb : target), x * step, y * step);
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
      const suffix = toolbarKey ? ' (' + toolbarKey + ')' : '';
      const handleLabel = t('툴바 펼치기') + suffix;
      for (const el of [handle, collapse]) {
        if (toolbarKey) el.setAttribute('aria-keyshortcuts', toolbarKey.replace(/^Ctrl\+/, 'Control+'));
        else el.removeAttribute('aria-keyshortcuts');
      }
      if (open()) cue.hide();
      else if (handle.inert) cue.reveal();
      handle.inert = open();
      handle.setAttribute('aria-expanded', String(open()));
      label(collapse, t('툴바 접기') + suffix);
      chip.setAttribute('aria-description', hint);
      label(handle, handleLabel, handleLabel + ' · ' + hint);
      handle.setAttribute('aria-description', hint);
      label(pin, t(pinned ? '툴바 고정 해제' : '툴바 고정'));
      pin.setAttribute('aria-pressed', String(pinned));
      label(detach, t('성능 정보 분리'));
      panel.setAttribute('aria-label', t('성능 정보'));
      values.setAttribute('aria-label', t('성능 정보 이동'));
      values.setAttribute('aria-description', hint);
      label(close, t('성능 정보를 툴바에 합치기'));
      if (options) {
        perfSwitch.setAttribute('aria-checked', String(detached));
        reset.disabled = !positions.bar && !positions.perf;
      }
      place();
    }

    // Every floating surface shares this opacity. Half the travel keeps panels legible
    // over a white page: 0% is solid and the 40% maximum still leaves 80% of the surface.
    function setLevel(value) {
      level = Number.isInteger(value) ? clamp(value, 0, 40) : 32;
      glassStyle.setProperty('--vt-alpha', String((200 - level) / 200));
      for (const { input, readout } of sliders.values()) {
        input.value = String(level);
        readout.textContent = level + '%';
        input.setAttribute('aria-valuetext', readout.textContent);
      }
    }
    window.addEventListener('storage', e => {
      if (peer && e.key === key) setLevel(TD.peerSetting(key, peer)?.transparency);
    });

    function transparencyControl(prefix) {
      if (!sliders.has(prefix)) {
        const input = h('input', { id: prefix + '-transparency', type: 'range',
          attrs: { min: '0', max: '40', step: '1' }, on: {
            input: () => setLevel(input.valueAsNumber),
            change: () => store({ transparency: level }),
          } });
        const readout = h('output', { attrs: { for: input.id } });
        const title = h('span');
        const row = h('label', { class: 'vt-transparency' }, [title, input, readout]);
        sliders.set(prefix, { row, title, input, readout });
        setLevel(level);
      }
      const { row, title, input } = sliders.get(prefix);
      title.textContent = t('배경 투명도');
      input.setAttribute('aria-label', title.textContent);
      return row;
    }

    function settings(cpop) {
      const slider = transparencyControl('custom');
      if (!options) {
        perfSwitch = TD.switchBtn(detached, t('성능 정보 분리'), setDetached, { id: 'custom-perf' });
        reset = h('button', { class: 'btn ghost sm', id: 'custom-reset-position', type: 'button',
          on: { click: () => {
            positions.bar = positions.perf = null;
            store(positions);
            perfSwitch.focus({ preventScroll: true });
            refresh();
          } } }, [icon('sync', true), h('span')]);
        options = h('div', { class: 'vt-options' }, [
          h('div', {}, [h('strong'), perfSwitch]),
          slider, reset,
        ]);
        $('.cp-mode', cpop).after(options);
      }
      $('#click-only-desc', cpop).textContent = t('툴바 · 빠른 액션 공통');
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
      setLevel(saved.transparency);
      positions.bar = point(saved.bar);
      positions.perf = point(saved.perf);
      setDetached(saved.detached === true, false);
      if (pinned) reveal();
    }
    const observer = new ResizeObserver(place);
    for (const el of [tb, handle, panel, ...$$('.pop', ov)]) observer.observe(el);
    window.addEventListener('resize', place);
    refresh();
    return { connect, pinned: () => pinned, dragging: () => !!drag, settings, transparencyControl, refresh,
      shortcut(value) { toolbarKey = value; refresh(); } };
  }
  window.TD.viewerTools = { create };
})();

/* Floating viewer controls. Keep one copy of the live latency and FPS nodes. */
(() => {
  'use strict';
  const TD = window.TD;
  const { $, $$, h, t, ib, icon } = TD;
  const key = 'td.viewerTools', edge = 8;
  // Register before the viewer's click-only toolbar and double-Escape shortcuts.
  let dismissDetails = null;
  window.addEventListener('keydown', e => {
    if (e.key === 'Escape' && !e.ctrlKey && !e.shiftKey && !e.altKey && !e.metaKey) dismissDetails?.(e);
  }, true);
  const clamp = (value, min, max) => Math.max(min, Math.min(value, max));
  function videoRate(bits) {
    const units = ['bit/s', 'kbit/s', 'Mbit/s', 'Gbit/s', 'Tbit/s', 'Pbit/s'];
    // Round before choosing the unit so 999,999 bit/s becomes 1 Mbit/s.
    let rate = Number(bits.toPrecision(3)), unit = 0;
    while (rate >= 1000 && unit < units.length - 1) {
      rate /= 1000;
      unit++;
    }
    return rate + ' ' + units[unit];
  }
  function point(value) {
    if (!value || !Number.isFinite(value.x) || !Number.isFinite(value.y)) return null;
    const position = { x: clamp(value.x, 0, 1), y: clamp(value.y, 0, 1) };
    for (const key of ['anchorX', 'anchorY']) {
      if (Number.isFinite(value[key])) position[key] = clamp(value[key], 0, 1);
    }
    return position;
  }
  function create({ toggle, open, reveal, closePop, focus, canDrag, prepare, placed, swallow, edgePositions = () => [] }) {
    const ov = $('#ov'), tb = $('#tb'), handle = $('#handle'), chip = $('#chip');
    const ms = $('#c-ms'), fps = $('#c-fps'), separator = ms.nextElementSibling;
    const codec = $('#c-codec');
    const codecSeparator = codec?.previousElementSibling?.classList.contains('c-sep-codec') ? codec.previousElementSibling : null;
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
    const values = h('span', { class: 'perf-values', attrs: {
      role: 'button', tabindex: '0', 'aria-controls': 'perf-details', 'aria-expanded': 'false',
    } });
    const details = h('dl', { id: 'perf-details', hidden: true });
    const fields = ['rtt', 'p50', 'p95', 'quality', 'fps', 'video-fps', 'video-rate'].map(name => {
      const value = h('dd', { id: 'perf-' + name });
      details.append(h('dt'), value);
      return value;
    });
    const panel = h('section', { id: 'perf-panel', hidden: true, attrs: { role: 'group' } }, [values, close, details]);
    const perfStyle = styleFor('#perf-panel', panel);
    chip.before(collapse);
    chip.after(detach);
    $('#b-custom').before(pin);
    document.body.append(panel);
    // The label now depends on whether the toolbar is open.
    handle.removeAttribute('data-i18n-attr');
    const transferText = h('span');
    const transfer = h('span', { id: 'folded-transfer', class: 'folded-status', hidden: true, data: { count: 0, percent: '' }, attrs: { 'aria-hidden': 'true' } },
      [icon('folder', true), transferText]);
    handle.append(transfer);
    let transferCount = 0, transferPercent = null, destroyed = false;
    ov.classList.add('tools');
    let cueX = 0, cueY = 0;
    const cue = TD.edgeCue(handle, e => Math.abs(e.clientX - cueX) <= 140 && Math.abs(e.clientY - cueY) <= 56 && canDrag());

    let metrics = null;
    function renderMetrics() {
      const queue = us => us == null ? '—' : (us / 1000).toFixed(1) + ' ms';
      const quality = { auto: '자동', balanced: '균형', lowBandwidth: '저대역폭', sharpText: '선명한 텍스트' };
      const labels = [t('왕복 시간 (RTT)'), t('IPC 대기 시간') + ' p50', t('IPC 대기 시간') + ' p95',
        t('화질'), t('요청 FPS 상한'), t('수신 FPS (선택한 모니터)'), t('영상 수신 속도')];
      const tenths = metrics?.videoFpsTenths, bits = metrics?.videoBitsPerSecond;
      const hasVideo = Number.isInteger(tenths) && tenths >= 0 && tenths <= 0xffffffff &&
        Number.isSafeInteger(bits) && bits >= 0;
      const data = [
        metrics?.rttMs == null ? '—' : metrics.rttMs + ' ms',
        queue(metrics?.queueP50Us), queue(metrics?.queueP95Us),
        metrics ? t(quality[metrics.effectiveQuality]) : '—',
        metrics ? metrics.effectiveFps + ' fps' + (metrics.powerSaving ? ' · ' + t('절전') : '') : '—',
        hasVideo ? tenths / 10 + ' fps' : '—',
        hasVideo ? videoRate(bits) : '—',
      ];
      fields.forEach((field, i) => {
        const title = field.previousElementSibling;
        if (title.textContent !== labels[i]) title.textContent = labels[i];
        if (field.textContent !== data[i]) field.textContent = data[i];
      });
    }
    function updateMetrics(dtoOrNull) {
      if (destroyed || (!dtoOrNull && !metrics)) return;
      metrics = dtoOrNull;
      if (!details.hidden || !metrics) renderMetrics();
    }
    function escapeDetails(e) {
      if (drag) return;
      e.preventDefault();
      e.stopImmediatePropagation();
      swallow?.(e);
      setDetails(false);
      values.focus({ preventScroll: true });
    }
    function setDetails(show) {
      if (show === !details.hidden) return;
      if (show) {
        prepare();
        closePop();
        TD.tooltip.hide();
        renderMetrics();
        values.focus({ preventScroll: true });
      }
      details.hidden = !show;
      dismissDetails = show ? escapeDetails : null;
      if (show) delete values.dataset.tip;
      else values.dataset.tip = t('성능 정보 상세');
      values.setAttribute('aria-expanded', String(show));
      if (show) {
        place();
        details.scrollTop = 0;
      }
    }
    function outside(e) {
      if (details.hidden || panel.contains(e.target)) return;
      const canvasInput = e.type !== 'focusin' && e.target.matches?.('.rc');
      if (e.type === 'wheel' && !canvasInput) return;
      setDetails(false);
      if (canvasInput) {
        e.preventDefault();
        e.stopImmediatePropagation();
        focus();
      }
    }
    window.addEventListener('pointerdown', outside, true);
    window.addEventListener('wheel', outside, { capture: true, passive: false });
    document.addEventListener('focusin', outside);
    // Pointer capture can retarget the click from a number to the panel.
    panel.addEventListener('click', e => {
      if (close.contains(e.target) || details.contains(e.target) || (e.detail && skipClick)) return;
      if (detached && canDrag()) setDetails(details.hidden);
    });
    values.addEventListener('keydown', e => {
      if ((e.key !== 'Enter' && e.key !== ' ') || e.ctrlKey || e.altKey || e.metaKey) return;
      e.preventDefault();
      e.stopPropagation();
      if (!e.repeat && canDrag()) setDetails(details.hidden);
    });
    function setDetached(next, persist = true) {
      if (detached !== next) {
        setDetails(false);
        detached = next;
        const nodes = codecSeparator && codec ? [ms, separator, fps, codecSeparator, codec] : [ms, separator, fps];
        (detached ? values : chip).append(...nodes);
        panel.hidden = !detached;
        detach.hidden = $('.c-sep-ms', chip).hidden = detached;
        if (persist) store({ detached });
      }
      refresh();
    }

    // Persist each surface's normalized travel. Hidden controls never reserve space.
    function travel(kind, target) {
      const box = (kind === 'perf' ? panel : tb).getBoundingClientRect();
      const w = Math.max(0, innerWidth - box.width);
      const h = Math.max(0, innerHeight - box.height);
      const saved = positions[kind];
      const left = saved ? saved.x * w : kind === 'bar' ? w / 2 : Math.max(0, w - edge);
      const top = saved ? saved.y * h : Math.min(h, kind === 'bar' ? edge : tb.offsetHeight + 2 * edge);
      const grip = target === handle ? handle.getBoundingClientRect() : null;
      return { w, h, left, top, box, grip };
    }
    // Use the same point on the bar at every grip size. At a viewport boundary
    // the bar can run out of travel before the smaller grip reaches the edge.
    function gripOffset(fraction, anchor, size, grip) {
      const pivot = fraction === 0 || fraction === 1 ? anchor ?? fraction : .5;
      return clamp(pivot * size - grip / 2, 0, size - grip);
    }
    function moveGripAxis(next, axis, anchor, start, grip, size, travel) {
      // Distinguish both docks even when the bar fills the viewport.
      if (start <= 0 || start + grip >= travel + size) {
        next[axis] = start <= 0 ? 0 : 1;
        return;
      }
      const center = start + grip / 2;
      const offset = clamp(center - size / 2, 0, travel);
      next[axis] = travel ? offset / travel : 0;
      // Only a clamped bar needs an explicit pivot across folds and reconnects.
      if (offset === 0 || offset === travel) next[anchor] = (center - offset) / size;
    }
    function px(style, name, value) {
      const property = '--vt-' + name, val = value + 'px';
      if (style.getPropertyValue(property) !== val) style.setProperty(property, val);
    }
    let placementFrame = 0;
    function schedulePlace() {
      if (!placementFrame) placementFrame = requestAnimationFrame(place);
    }
    function place() {
      if (placementFrame) cancelAnimationFrame(placementFrame);
      placementFrame = 0;
      // Measure all surfaces before changing any position or style.
      const { left, top, box, grip } = travel('bar', handle);
      const savedBar = positions.bar;
      const dx = gripOffset(savedBar?.x, savedBar?.anchorX, box.width, grip.width);
      const dy = savedBar ? gripOffset(savedBar.y, savedBar.anchorY, box.height, grip.height) : -top;
      cueX = left + dx + grip.width / 2;
      cueY = top + dy + grip.height / 2;
      const p = detached && travel('perf');
      const info = p && !details.hidden && details.getBoundingClientRect();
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
      handle.dataset.dock = top + dy <= 0 ? 'top'
        : top + dy + grip.height >= innerHeight ? 'bottom'
        : left + dx <= 0 ? 'left'
        : left + dx + grip.width >= innerWidth ? 'right'
        : 'float';
      px(barStyle, 'left', left);
      px(barStyle, 'top', top);
      px(barStyle, 'handle', dx);
      px(barStyle, 'handle-y', dy);
      if (p) {
        px(perfStyle, 'left', p.left);
        px(perfStyle, 'top', p.top);
        panel.classList.toggle('close-left', closeLeft);
        if (info) {
          const x = p.left + (p.box.width - info.width) / 2;
          px(perfStyle, 'details-x', clamp(x, edge, innerWidth - edge - info.width) - p.left);
          // Anchor to the readout so wrapping never changes the chosen side.
          const above = p.top, below = p.h - p.top;
          details.classList.toggle('above', above > below);
          px(perfStyle, 'details-room', Math.max(0, Math.max(above, below) - edge));
        }
      }
      placed?.();
      if (!pop) return;
      const above = top - edge - 6, below = innerHeight - top - box.height - edge - 6;
      ov.classList.toggle('above', above > below);
      px(barStyle, 'pop-x', clamp((editingCenter ?? center) - w / 2, edge, innerWidth - w - edge) - left);
      px(barStyle, 'pop-height', Math.max(48, above, below));
    }

    function shift(kind, origin, dx, dy) {
      const { grip, box, w, h } = origin;
      if (grip) {
        const next = {};
        moveGripAxis(next, 'x', 'anchorX', grip.left + dx, grip.width, box.width, w);
        moveGripAxis(next, 'y', 'anchorY', grip.top + dy, grip.height, box.height, h);
        positions.bar = next;
      } else {
        const x = w ? clamp((origin.left + dx) / w, 0, 1) : 0;
        const y = h ? clamp((origin.top + dy) / h, 0, 1) : 0;
        positions[kind] = { x, y };
      }
      if (drag && !placementFrame) placementFrame = requestAnimationFrame(place);
    }
    function start(target, kind, e) {
      if (kind === 'perf') e.stopPropagation();
      if (details.contains(e.target)) return;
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
    document.addEventListener('visibilitychange', () => {
      if (document.hidden) finish(null, false);
    });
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
        shift(kind, travel(kind, target), x * step, y * step);
        store({ [kind]: positions[kind] });
        refresh();
      });
    }

    function label(el, text, tip = text) {
      el.setAttribute('aria-label', text);
      el.dataset.tip = tip;
    }
    function setTransfer(count, percent) {
      if (destroyed || (count === transferCount && percent === transferPercent)) return;
      transferCount = count;
      transferPercent = percent;
      transfer.dataset.count = String(count);
      transfer.dataset.percent = percent === null ? '' : String(percent);
      const progress = percent === null ? '…' : percent + '%';
      transferText.textContent = count ? (count > 99 ? '99+' : count) + ' · ' + progress : '';
      refreshHandle();
    }
    function refreshHandle() {
      transfer.hidden = !transferCount || open();
      let text = t('툴바 펼치기') + (toolbarKey ? ' (' + toolbarKey + ')' : '');
      if (!transfer.hidden) {
        text += ' · ' + t('파일 전송 {n}건 진행 중', { n: transferCount });
        if (transferPercent !== null) text += ' · ' + transferPercent + '%';
      }
      label(handle, text, text + ' · ' + t('드래그하거나 방향키로 이동'));
    }
    function refresh() {
      const hint = t('드래그하거나 방향키로 이동');
      const suffix = toolbarKey ? ' (' + toolbarKey + ')' : '';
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
      refreshHandle();
      handle.setAttribute('aria-description', hint);
      label(pin, t(pinned ? '툴바 고정 해제' : '툴바 고정'));
      pin.setAttribute('aria-pressed', String(pinned));
      label(detach, t('성능 정보 분리'));
      panel.setAttribute('aria-label', t('성능 정보'));
      values.setAttribute('aria-label', t('성능 정보 상세'));
      if (details.hidden) values.dataset.tip = t('성능 정보 상세');
      values.setAttribute('aria-description', hint);
      if (!details.hidden) renderMetrics();
      label(close, t('성능 정보를 툴바에 합치기'));
      if (options) {
        perfSwitch.setAttribute('aria-checked', String(detached));
        reset.disabled = !positions.bar && !positions.perf && !edgePositions().some(edge => edge.changed());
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
            for (const edge of edgePositions()) edge.reset();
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
      $('span:last-child', reset).textContent = t('모든 바와 성능 정보 위치 복원');
      refresh();
    }

    function connect(peerId) {
      setDetails(false);
      updateMetrics(null);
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
    window.addEventListener('resize', schedulePlace);
    function destroy() {
      setDetails(false);
      window.removeEventListener('pointerdown', outside, true);
      window.removeEventListener('wheel', outside, true);
      document.removeEventListener('focusin', outside);
      setTransfer(0, null);
      destroyed = true;
      if (placementFrame) { cancelAnimationFrame(placementFrame); placementFrame = 0; }
      observer.disconnect();
      window.removeEventListener('resize', schedulePlace);
    }
    window.addEventListener('pagehide', destroy);
    refresh();
    return { connect, pinned: () => pinned, dragging: () => !!drag, settings, transparencyControl, refresh, destroy,
      updateMetrics, setTransfer, key: () => toolbarKey, shortcut(value) { toolbarKey = value; refresh(); } };
  }
  window.TD.viewerTools = { create };
})();

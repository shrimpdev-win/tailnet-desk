/* Local picker. No canvases or subscription changes are needed to list destinations. */
(() => {
  'use strict';
  const TD = window.TD;
  const { h, t } = TD;
  const failures = {
    noWindow: '옮길 창을 클릭한 뒤 다시 시도하세요. 메뉴와 도구 창은 옮길 수 없습니다',
    wrongMonitor: '다른 화면의 창을 가져오려면 원격 PC의 TailnetDesk를 업데이트하세요',
    protected: '보호된 창은 원격으로 옮길 수 없습니다',
    changed: '창이나 화면이 변경됐습니다. 다시 선택하세요',
    expired: '시간이 지났습니다. 창을 다시 선택하세요',
    unavailable: '화면을 사용할 수 없습니다. 모니터 연결을 확인하세요',
    forbidden: '지금은 창을 옮길 수 없습니다. 원격 제어 상태를 확인하세요',
    busy: '요청이 밀려 창 작업을 시작하지 못했습니다',
  };
  const tell = (code, kind) => t(failures[code] || (kind === 'inspect' ? '원격 PC의 활성 창을 확인할 수 없습니다' :
    kind === 'undo' ? '창을 원래 위치로 되돌리지 못했습니다' : '창을 옮기지 못했습니다. 창 상태를 확인하세요'));

  // Prefer the real monitor geometry. Switch to a scannable, scrollable list
  // instead of shrinking targets when displays overlap or space is limited.
  function arrange(grid, screens) {
    const x = Math.min(...screens.map(m => m.originX)), y = Math.min(...screens.map(m => m.originY));
    const w = Math.max(...screens.map(m => m.originX + m.width - x));
    const height = Math.max(...screens.map(m => m.originY + m.height - y));
    const scale = Math.min(grid.clientWidth / w, 162 / height);
    const rects = screens.map(m => ({
      x: (m.originX - x) * scale, y: (m.originY - y) * scale,
      w: m.width * scale, h: m.height * scale,
    }));
    if (!(scale > 0) || !Number.isFinite(scale) || rects.some((a, i) => !(a.w >= 74 && a.h >= 55) ||
      rects.slice(i + 1).some(b => a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h))) return;
    grid.classList.add('geographic');
    grid.style.height = Math.ceil(height * scale) + 'px';
    const offset = (grid.clientWidth - w * scale) / 2;
    for (const [i, b] of Array.from(grid.children).entries()) {
      const r = rects[i];
      Object.assign(b.style, { left: (offset + r.x + 2) + 'px', top: (r.y + 2) + 'px', width: (r.w - 4) + 'px', height: (r.h - 4) + 'px' });
    }
  }

  function create({ request, block, version, screens, label, rect, focus, show, swallow, beforeOpen }) {
    let picker, job, warning;
    const points = new Map();
    function point(id, e) { points.set(id, { x: e.clientX, y: e.clientY }); }
    function dismiss(restore = true) {
      if (!picker) return;
      const p = picker;
      picker = null;
      p.controller.abort();
      clearTimeout(p.expiry);
      p.layer.remove();
      TD.tooltip.hide();
      if (restore) focus();
    }
    // A failed inspection must not replace the last move's undo action.
    function clearWarning() {
      warning?.toast.close();
      warning = null;
    }
    function warn(message) {
      if (warning?.message === message && warning.toast.el.isConnected) return;
      clearWarning();
      warning = { message, version: version(), toast: TD.toast(message, 'warn', { key: 'move-error' }) };
    }
    function retire() {
      clearTimeout(job.timer);
      job.toast?.close();
      job = null;
    }
    function check() {
      if (!picker && !job && !warning) return;
      const generation = version();
      if (picker && (generation !== picker.version || block(picker.anchor))) dismiss(false);
      if (job && (generation !== job.version || (!job.pending && !job.toast.el.isConnected))) retire();
      if (warning && (generation !== warning.version || !warning.toast.el.isConnected)) clearWarning();
    }
    function waiting() {
      if (!job?.pending || job.version !== version() || job.toast?.el.isConnected) return;
      clearTimeout(job.timer);
      job.toast = TD.toast(t('원격 PC의 응답을 기다리고 있습니다'), 'info', { key: 'move-wait', ms: 20000 });
    }
    async function execute(operation, generation, target) {
      if (job?.pending || version() !== generation) return;
      if (job) retire();
      clearWarning();
      const current = job = { version: generation, pending: true, timer: setTimeout(waiting, 950) };
      let result;
      try { result = await request(operation); }
      catch { /* A lost IPC reply is not evidence that the write failed. */ }
      // The input queue returns false without sending. A reply from a retired
      // connection must not replace a newer result or offer its undo token.
      if (job !== current) return;
      if (result === false || version() !== generation) { retire(); return; }
      clearTimeout(current.timer);
      current.toast?.close();
      current.pending = false;
      if (operation.kind === 'undo' && result?.code === 'undone') {
        current.toast = TD.toast(t('창을 원래 위치로 되돌렸습니다'), 'ok');
      } else if (operation.kind === 'move' && result?.code === 'moved') {
        const n = screens().findIndex(m => m.id === target.id) + 1;
        const valid = () => job === current && version() === generation;
        const actions = [{ label: t('{n}번 보기', { n }), run: () => { if (valid()) show(target.id); } }];
        if (result.token) actions.push({ label: t('실행 취소'), run: () => {
          if (!valid()) return;
          const reason = block();
          if (reason) { warn(reason); return; }
          execute({ kind: 'undo', sourceId: operation.sourceId, token: result.token }, generation);
        } });
        current.toast = TD.toast(t('{n}번 모니터로 이동했습니다', { n }), 'ok', { key: 'move-result', ms: 11000, actions });
      } else if (!result || result.code === 'unknown') {
        current.toast = TD.toast(t(operation.kind === 'undo' ? '창을 되돌렸는지 확인할 수 없습니다' :
          '창 이동 여부를 확인할 수 없습니다'), 'info', { key: 'move-unconfirmed' });
      } else {
        job = null;
        warn(tell(result.code, operation.kind));
      }
    }
    async function open(anchor) {
      if (picker || TD.dialogOpen()) return;
      if (job?.pending) { waiting(); return; }
      const reason = block(anchor);
      if (reason) { warn(reason); return; }
      const area = rect(anchor);
      if (!area || !area.width || !area.height) return;
      const list = screens().slice(), generation = version();
      beforeOpen();
      const controller = new AbortController();
      const options = { signal: controller.signal };
      const title = h('strong', { class: 'ell', text: t('활성 창 확인 중') });
      const grid = h('div', { class: 'move-map' });
      const dimensions = h('span', { class: 'move-size', attrs: { 'aria-hidden': 'true' } });
      const hint = h('small', { text: t('번호 또는 방향키와 Enter로 이동 · Esc로 취소') });
      const panel = h('section', { class: 'move-panel', attrs: { role: 'dialog', 'aria-modal': 'true', 'aria-label': t('창 옮기기'), tabindex: '-1', 'aria-busy': 'true' } }, [
        h('div', { class: 'move-head' }, [TD.icon('window'), title, dimensions, TD.ib('close', t('닫기 · Esc'), () => dismiss())]),
        grid, hint,
      ]);
      const layer = h('div', { class: 'move-back' }, [panel]);
      // The visible pane anchors the picker. Only the host knows which screen
      // currently owns the foreground window, even outside this viewer.
      const p = picker = { anchor, version: generation, controller, layer };
      let selected = -1, captured = null, current = -1;
      function highlight(index, keyboard = false) {
        const screen = list[index];
        dimensions.textContent = screen ? screen.width + '×' + screen.height : '';
        selected = index;
        for (const [i, b] of buttons.entries()) b.classList.toggle('chosen', i === index);
        if (keyboard && index >= 0) buttons[index].focus({ preventScroll: false });
      }
      function choose(index) {
        if (picker !== p) return;
        if (index < 0 || index === current || !list[index]) { dismiss(); return; }
        if (!p.token) return;
        check();
        if (picker !== p) return;
        dismiss();
        execute({ kind: 'move', sourceId: list[current].id, destinationId: list[index].id, token: p.token }, generation, list[index]);
      }
      const buttons = list.map((m, i) => {
        const kind = t(m.isVirtual ? '가상' : '모니터');
        const tooltip = [label(m), m.width + '×' + m.height].join(' · ');
        const b = h('button', { type: 'button', class: 'move-screen', data: { id: m.id },
          attrs: { 'aria-label': tooltip, 'aria-disabled': 'true' } }, [
          h('b', { text: String(i + 1) }), h('span', { class: 'ell', text: kind }),
        ]);
        b.addEventListener('pointermove', e => { if (!captured && (e.movementX || e.movementY)) highlight(i); });
        b.addEventListener('pointerleave', () => { if (!captured && selected === i) highlight(-1); });
        b.addEventListener('click', e => { if (!e.detail) choose(i); });
        return b;
      });
      grid.append(...buttons);
      const inset = Math.min(6, area.width / 25, area.height / 25);
      panel.style.width = Math.min(Math.max(300, list.length * 105 + 28), 480, area.width - 2 * inset) + 'px';
      panel.style.maxHeight = area.height - 2 * inset + 'px';
      document.body.append(layer);
      arrange(grid, list);
      const box = panel.getBoundingClientRect(), last = points.get(anchor);
      const pos = last && last.x >= area.left && last.x <= area.right && last.y >= area.top && last.y <= area.bottom ?
        last : { x: area.left + area.width / 2, y: area.top + area.height / 2 };
      panel.style.left = Math.max(area.left + inset, Math.min(pos.x - box.width / 2, area.right - inset - box.width)) + 'px';
      panel.style.top = Math.max(area.top + inset, Math.min(pos.y - box.height / 2, area.bottom - inset - box.height)) + 'px';
      panel.focus({ preventScroll: true });
      const hit = e => buttons.indexOf(document.elementFromPoint(e.clientX, e.clientY)?.closest('.move-screen'));
      layer.addEventListener('contextmenu', e => e.preventDefault());
      layer.addEventListener('pointerdown', e => {
        e.stopPropagation();
        if (!e.isPrimary || e.button !== 0) return;
        if (e.target === layer) { e.preventDefault(); dismiss(); return; }
        const from = hit(e);
        if (from < 0 || !p.token) return;
        e.preventDefault();
        captured = { id: e.pointerId, from };
        layer.setPointerCapture(e.pointerId);
        if (from === current) panel.classList.add('carrying');
      });
      layer.addEventListener('pointermove', e => {
        if (captured?.id === e.pointerId && captured.from === current) highlight(hit(e));
      });
      layer.addEventListener('pointerup', e => {
        if (captured?.id !== e.pointerId) return;
        const { from } = captured;
        captured = null;
        const to = hit(e);
        choose(from === current || from === to ? to : -1);
      });
      layer.addEventListener('pointercancel', () => dismiss());
      layer.addEventListener('lostpointercapture', e => { if (captured?.id === e.pointerId) dismiss(); });
      window.addEventListener('keydown', e => {
        e.stopImmediatePropagation();
        e.preventDefault();
        swallow(e);
        if (e.key === 'Escape') { dismiss(); return; }
        if (captured || !p.token) return;
        const n = /^(?:Digit|Numpad)([1-9])$/.exec(e.code);
        if (n && list[Number(n[1]) - 1] && !e.repeat) choose(Number(n[1]) - 1);
        else if ((e.key === 'Enter' || e.key === ' ') && selected >= 0 && !e.repeat) choose(selected);
        else if (['ArrowRight', 'ArrowDown', 'ArrowLeft', 'ArrowUp', 'Tab'].includes(e.key)) {
          const step = /Left|Up/.test(e.key) || (e.key === 'Tab' && e.shiftKey) ? -1 : 1;
          highlight(((selected < 0 ? current : selected) + step + list.length) % list.length, true);
        } else if (e.key === 'Home' || e.key === 'End') highlight(e.key === 'Home' ? 0 : list.length - 1, true);
      }, { ...options, capture: true });
      const cancel = () => dismiss(false);
      window.addEventListener('blur', cancel, options);
      window.addEventListener('resize', cancel, options);
      document.addEventListener('visibilitychange', () => { if (document.hidden) cancel(); }, options);
      document.addEventListener('focusin', e => { if (!layer.contains(e.target)) cancel(); }, options);
      let result;
      try { result = await request({ kind: 'inspect', sourceId: anchor }, () => p === picker); }
      catch { /* A timed out request cannot authorize a later move. */ }
      if (p !== picker) return;
      check();
      if (p !== picker) return;
      if (result === false) { dismiss(); return; }
      if (result?.code !== 'ready' || !result.token) {
        dismiss();
        warn(tell(result?.code, 'inspect'));
        return;
      }
      const source = result.sourceId ?? anchor;
      current = list.findIndex(m => m.id === source);
      if (current < 0) {
        dismiss();
        warn(tell('changed'));
        return;
      }
      clearWarning();
      p.token = result.token;
      title.textContent = TD.safeDisplay(result.title || t('활성 창'));
      if (title.scrollWidth > title.clientWidth) title.dataset.tip = title.textContent;
      panel.setAttribute('aria-label', t('창 옮기기') + ' · ' + title.textContent);
      panel.setAttribute('aria-busy', 'false');
      for (const [i, b] of buttons.entries()) {
        b.removeAttribute('aria-disabled');
        b.setAttribute('aria-current', String(i === current));
        const marker = i === current ? t('창 위치') : list[i].id === anchor ? t('이 화면') : '';
        if (marker) {
          b.querySelector('span').textContent = marker;
          b.setAttribute('aria-label', b.getAttribute('aria-label') + ' · ' + marker);
        }
      }
      if (source !== anchor && selected < 0) highlight(list.findIndex(m => m.id === anchor));
      p.expiry = setTimeout(() => { dismiss(); warn(tell('expired')); }, result.expiresInMs ?? 30000);
    }
    return { open, point, check, dismiss, active: () => !!picker, busy: () => !!job?.pending };
  }
  TD.windowMove = { create };
})();

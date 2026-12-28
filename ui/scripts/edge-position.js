/* The two side drawers share one local gesture. A bar can move only along its edge. */
(() => {
  'use strict';
  const TD = window.TD;
  const key = 'td.viewerTools';
  const clamp = value => Math.max(0, Math.min(1, value));
  let drag;

  // Keep capture on Escape until release. A cancelled local drag must not click the remote desktop.
  window.addEventListener('keydown', e => {
    if (!drag) return;
    e.preventDefault();
    e.stopImmediatePropagation();
    drag.swallow?.(e);
    if (e.key === 'Escape') drag.cancel();
  }, true);
  for (const name of ['blur', 'resize', 'pagehide']) window.addEventListener(name, () => drag?.stop());
  document.addEventListener('visibilitychange', () => { if (document.hidden) drag?.stop(); });

  function create({ field, place, allowed, prepare, swallow, dropped }) {
    let peer, fraction = null;
    const read = () => {
      const value = TD.peerSetting(key, peer)?.[field];
      return Number.isFinite(value) ? clamp(value) : null;
    };
    function set(value) {
      if (fraction === value) return;
      fraction = value;
      place();
    }
    function save() {
      if (!peer) return;
      TD.savePeerSetting(key, peer, { ...TD.peerSetting(key, peer), [field]: fraction });
      if (read() !== fraction) TD.toast(TD.t('바 위치를 저장하지 못했습니다'), 'warn', { key: 'bar-position' });
    }
    window.addEventListener('storage', e => {
      if (peer && (e.key === key || e.key === null) && drag?.field !== field) set(read());
    });
    // Geometry is the free travel in CSS pixels, not the whole screen. A resized
    // pane and an action rail with more buttons can use the same saved fraction.
    function bind(button, measure, navigation = false) {
      let skipClick = false;
      button.classList.add('edge-move');
      button.setAttribute('aria-description', TD.t(navigation ? '드래그 또는 Shift+↑↓로 위치 조절' : '드래그 또는 ↑↓로 위치 조절 · Home으로 복원'));
      button.addEventListener('pointerdown', e => {
        if (!e.isPrimary || e.button || drag || !allowed()) return;
        skipClick = false;
        const { top, travel } = measure();
        if (travel <= 0) return;
        const previous = fraction, id = e.pointerId, start = e.clientY;
        e.preventDefault();
        e.stopPropagation();
        button.setPointerCapture(id);
        const cancel = () => {
          skipClick = true;
          set(previous);
        };
        const current = drag = { field, cancel, stop: finish, swallow };
        let moved = false;
        function move(event) {
          if (event.pointerId !== id || skipClick) return;
          const dy = event.clientY - start;
          if (!moved) {
            if (Math.abs(dy) < 4) return;
            moved = true;
            prepare?.();
            button.classList.add('moving');
            TD.tooltip.hide();
          }
          set(clamp((top + dy) / travel));
        }
        function finish(event) {
          if (drag !== current || (event && event.pointerId !== id)) return;
          if (event?.type === 'pointerup') move(event);
          else cancel();
          drag = null;
          if (moved && !skipClick) save();
          skipClick ||= moved;
          button.classList.remove('moving');
          button.removeEventListener('pointermove', move);
          for (const name of ['pointerup', 'pointercancel', 'lostpointercapture']) button.removeEventListener(name, finish);
          if (button.hasPointerCapture(id)) button.releasePointerCapture(id);
          if (moved) requestAnimationFrame(dropped);
        }
        button.addEventListener('pointermove', move);
        for (const name of ['pointerup', 'pointercancel', 'lostpointercapture']) button.addEventListener(name, finish);
      });
      button.addEventListener('click', e => {
        if (e.detail && skipClick) { e.preventDefault(); e.stopImmediatePropagation(); }
      }, true);
      button.addEventListener('keydown', e => {
        if (e.altKey || e.ctrlKey || e.metaKey || (navigation && !e.shiftKey) || !allowed()) return;
        const sign = e.key === 'ArrowUp' ? -1 : e.key === 'ArrowDown' ? 1 : 0;
        if (!sign && e.key !== 'Home') return;
        e.preventDefault(); e.stopPropagation();
        swallow?.(e);
        const { top, travel } = measure();
        if (sign && travel <= 0) return;
        set(sign ? clamp((top + sign * (e.shiftKey && !navigation ? 32 : 8)) / travel) : null);
        save();
      });
    }
    return {
      bind,
      connect(id) { peer = id; set(read()); },
      offset: (travel, fallback) => fraction === null ? fallback : fraction * travel,
      changed: () => fraction !== null,
      moving: () => drag?.field === field,
      cancel() { if (drag?.field === field) drag.stop(); },
      reset() { if (fraction !== null) { set(null); save(); } },
    };
  }
  TD.edgePosition = { create };
})();

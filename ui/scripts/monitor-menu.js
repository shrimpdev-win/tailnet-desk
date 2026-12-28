/* Local monitor actions never own a remote pointer or forward a dismissing click. */
(() => {
  'use strict';
  const { h, icon, tooltip } = window.TD;
  let active = null;

  function close(restore = true) {
    const old = active;
    if (!old) return;
    active = null;
    old.controller.abort();
    old.layer.remove();
    old.anchor.setAttribute('aria-expanded', 'false');
    if (restore && old.anchor.isConnected && !old.anchor.inert && !old.anchor.hidden) {
      old.anchor.focus({ preventScroll: true });
    }
    if (old.onClose) old.onClose();
  }

  function open(anchor, title, entries, swallow, point = null, onClose = null) {
    close(false);
    tooltip.hide();
    const controller = new AbortController();
    const options = { signal: controller.signal };
    const box = h('div', { class: 'monitor-menu', attrs: { role: 'menu', 'aria-label': title } },
      [h('strong', { class: 'ell', text: title })]);
    const layer = h('div', { class: 'monitor-menu-layer' }, [box]);
    for (const item of entries) {
      const button = h('button', {
        class: 'btn ghost', type: 'button', disabled: item.disabled, data: { op: item.id },
        attrs: { role: 'menuitem', 'data-tip': item.reason || null, 'aria-description': item.reason || null },
        on: { click: () => { close(); item.run(); } },
      }, [icon(item.icon, true), h('span', { text: item.label })]);
      box.append(button);
    }
    const items = [...box.querySelectorAll('button:enabled')];
    active = { layer, controller, anchor, onClose };
    anchor.setAttribute('aria-expanded', 'true');
    document.body.append(layer);
    const size = box.getBoundingClientRect();
    let left, top;
    if (point && Number.isFinite(point.x) && Number.isFinite(point.y)) {
      left = Math.max(6, Math.min(point.x, innerWidth - size.width - 6));
      top = Math.max(6, Math.min(point.y > size.height + 12 ? point.y - size.height - 6 : point.y + 6,
        innerHeight - size.height - 6));
    } else {
      const r = anchor.getBoundingClientRect();
      left = Math.max(6, Math.min(r.left, innerWidth - size.width - 6));
      top = Math.max(6, Math.min(r.top > size.height + 12 ? r.top - size.height - 6 : r.bottom + 6,
        innerHeight - size.height - 6));
    }
    box.style.left = left + 'px';
    box.style.top = top + 'px';
    layer.addEventListener('pointerdown', e => {
      e.stopPropagation();
      if (e.target === layer) { e.preventDefault(); close(); }
    });
    layer.addEventListener('contextmenu', e => e.preventDefault());
    const dismiss = () => close(false);
    window.addEventListener('blur', dismiss, options);
    window.addEventListener('resize', dismiss, options);
    window.addEventListener('keydown', e => {
      e.stopImmediatePropagation();
      swallow(e);
      if (e.repeat && (e.key === 'Enter' || e.key === ' ')) { e.preventDefault(); return; }
      if (e.key === 'Enter' || e.key === ' ') return;
      e.preventDefault();
      if (e.key === 'Escape') { close(); return; }
      const i = items.indexOf(document.activeElement);
      const step = e.key === 'ArrowUp' || (e.key === 'Tab' && e.shiftKey) ? -1 : 1;
      if (e.key === 'Home') items[0]?.focus();
      else if (e.key === 'End') items.at(-1)?.focus();
      else if (['Tab', 'ArrowUp', 'ArrowDown'].includes(e.key)) items[(i + step + items.length) % items.length]?.focus();
    }, { ...options, capture: true });
    (items[0] || anchor).focus({ preventScroll: true });
  }

  window.TD.monitorMenu = { open, close, active: () => !!active };
})();

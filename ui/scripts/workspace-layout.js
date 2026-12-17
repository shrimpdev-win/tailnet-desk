/* Viewer order is independent of capture IDs and of which windows own video. */
(() => {
  'use strict';
  const TD = window.TD;
  const ORDER_KEY = 'td.monitorOrder';
  const SPLIT_KEY = 'td.splitLayout';
  const LAST_KEY = 'td.lastLayout';
  const NOTICE_KEY = 'td.layoutNotice';

  function zone(rect, x, y) {
    if (!(rect.width > 0 && rect.height > 0)) return null;
    const dx = (x - rect.left) / rect.width, dy = (y - rect.top) / rect.height;
    if (![dx, dy].every(n => n >= 0 && n <= 1)) return null;
    const distances = [dx, dy, 1 - dx, 1 - dy];
    const nearest = Math.min(...distances);
    if (nearest > 0.23 + Number.EPSILON) return 'swap';
    const index = distances.findIndex(n => n - nearest < 1e-12);
    return ['left', 'top', 'right', 'bottom'][index];
  }

  function rearrange(ids, from, to, edge) {
    const a = ids.indexOf(from), b = ids.indexOf(to);
    if (a < 0 || b < 0 || a === b || !edge) return ids;
    const next = ids.slice();
    if (edge === 'swap') {
      [next[a], next[b]] = [to, from];
    } else {
      next.splice(a, 1);
      next.splice(next.indexOf(to) + Number(edge === 'right' || edge === 'bottom'), 0, from);
    }
    return next.every((id, i) => id === ids[i]) ? ids : next;
  }

  // Host IDs retire after unplug. A changed or ambiguous output must not
  // inherit the position of another monitor just because it reused an ID.
  function key(m) {
    return JSON.stringify([m.name, !!m.isVirtual, m.originX, m.originY, m.width, m.height, m.dpiScalePercent]);
  }

  function snapshot(monitors, ids) {
    const byId = new Map(monitors.map(m => [m.id, key(m)]));
    const counts = new Map();
    for (const k of byId.values()) counts.set(k, (counts.get(k) || 0) + 1);
    const valid = [...new Set(ids)].filter(id => byId.has(id));
    // A subset (last visible or active screen) cannot disambiguate a pair
    // that had the same identity before disconnecting.
    return { ids: valid, screens: valid.map(id => counts.get(byId.get(id)) === 1 ? byId.get(id) : null) };
  }

  function restore(monitors, saved) {
    if (!Array.isArray(saved?.screens) || saved.screens.length > 64) return [];
    const matches = new Map();
    for (const m of monitors) {
      const k = key(m);
      matches.set(k, matches.has(k) ? null : m.id);
    }
    const chosen = [];
    for (const k of saved.screens) {
      const id = matches.get(k);
      if (Number.isInteger(id) && !chosen.includes(id) && saved.screens.indexOf(k) === saved.screens.lastIndexOf(k)) chosen.push(id);
    }
    return chosen;
  }

  function order(peer, monitors) {
    const known = restore(monitors, TD.peerSetting(ORDER_KEY, peer));
    return [...new Set([...known, ...monitors.map(m => m.id)])];
  }

  // Track all connected outputs, not just tiles that were streaming last time.
  // Re-enumeration and different capture IDs do not change the physical layout.
  function inventory(monitors) {
    return monitors.map(m => (m.isPrimary ? '1' : '0') + key(m)).sort();
  }

  function primary(monitors) {
    const main = monitors.find(m => m.isPrimary) || monitors[0];
    return { kind: 'primary', ids: main ? [main.id] : [] };
  }

  function initial(peer, monitors, preset, saved) {
    const last = preset === 'last' ? saved : null;
    const kind = last?.mode || preset;
    const restored = restore(monitors, last);
    if (last) {
      const changed = last.inventory !== undefined && JSON.stringify(last.inventory) !== JSON.stringify(inventory(monitors));
      const incomplete = last.screens !== undefined && (!Array.isArray(last.screens) || !restored.length ||
        restored.length !== last.screens.length || (last.ids?.length && restored.length !== last.ids.length));
      if (changed || incomplete || last.ids?.length > monitors.length) {
        return { ...primary(monitors), fallback: 'changed' };
      }
    }
    if (kind !== 'split' && kind !== 'allWindows') {
      return restored.length ? { kind: 'primary', ids: [restored[0]] } : primary(monitors);
    }
    // Older preferences carry a mode and count, but no monitor identity.
    const count = Math.min(4, last?.ids?.length || 4);
    const ids = (restored.length ? restored : order(peer, monitors)).slice(0, count);
    return { kind: ids.length > 1 ? kind : 'primary', ids };
  }

  function place(peer, monitors, visible) {
    // Keep the slots of hidden and detached monitors intact.
    let i = 0;
    const ids = order(peer, monitors).map(id => visible.includes(id) ? visible[i++] : id);
    TD.savePeerSetting(ORDER_KEY, peer, snapshot(monitors, ids));
  }

  function replace(peer, monitors, source, replacement) {
    const ids = order(peer, monitors);
    const next = rearrange(ids, source, replacement, 'swap');
    if (next !== ids) TD.savePeerSetting(ORDER_KEY, peer, snapshot(monitors, next));
  }

  function reset(peer, monitors) {
    TD.savePeerSetting(ORDER_KEY, peer, snapshot(monitors, monitors.map(m => m.id)));
    TD.savePeerSetting(SPLIT_KEY, peer, null);
  }

  function remember(peer, monitors, mine, opened) {
    const active = new Set([...mine, ...opened]);
    const ids = order(peer, monitors).filter(id => active.has(id)).slice(0, 4);
    const mode = ids.length > mine.length ? 'allWindows' : mine.length > 1 ? 'split' : 'primary';
    TD.savePeerSetting(LAST_KEY, peer, { mode, ...snapshot(monitors, ids), inventory: inventory(monitors) });
  }

  // A newly opened viewer covers the launcher. Hand the notice to that session
  // before creating its first window, then consume it once in the foreground.
  function notify(peer, sessionId, reason) {
    TD.savePeerSetting(NOTICE_KEY, peer, reason ? { sessionId, reason, until: Date.now() + 60000 } : null);
    return TD.peerSetting(NOTICE_KEY, peer)?.sessionId === sessionId;
  }
  function showNotice(peer, sessionId) {
    const notice = TD.peerSetting(NOTICE_KEY, peer);
    if (!notice || notice.sessionId !== sessionId) return;
    notify(peer, sessionId, null);
    if (notice.until > Date.now()) TD.toast(TD.t(noticeText(notice.reason)), 'info', { key: 'layout-fallback', ms: 4600 });
  }
  const noticeText = reason => reason === 'changed'
    ? '모니터 구성이 달라져 기본 배치로 열었습니다'
    : '이전 배치를 불러올 수 없어 기본 배치로 열었습니다';

  TD.layout = { ORDER_KEY, SPLIT_KEY, LAST_KEY, zone, rearrange, snapshot, restore, order, primary, initial, place, replace, reset, remember, notify, showNotice, noticeText };
})();

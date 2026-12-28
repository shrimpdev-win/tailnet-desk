/* Viewer order is independent of capture IDs and of which windows own video. */
(() => {
  'use strict';
  const TD = window.TD;
  const ORDER_KEY = 'td.monitorOrder';
  const SPLIT_KEY = 'td.splitLayout';
  const LAST_KEY = 'td.lastLayout';
  const NOTICE_KEY = 'td.layoutNotice';
  const opposite = { left: 'right', right: 'left', top: 'bottom', bottom: 'top' };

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
    if (a < 0 || b < 0 || a === b || (edge !== 'swap' && !Object.hasOwn(opposite, edge))) return ids;
    const next = ids.slice();
    if (edge === 'swap') {
      [next[a], next[b]] = [to, from];
    } else {
      next.splice(a, 1);
      next.splice(next.indexOf(to) + Number(edge === 'right' || edge === 'bottom'), 0, from);
    }
    return next.every((id, i) => id === ids[i]) ? ids : next;
  }

  // The 12px resize handles cover a 4px gutter and the edges of both panes.
  // Resolve these points geometrically, even if they hit the source or a sash.
  function dropAt(boxes, from, x, y, axis) {
    if (!Number.isFinite(x) || !Number.isFinite(y)) return null;
    let hit = null, nearest = 8;
    for (const box of boxes) {
      if (box.id === from || !(box.width > 0 && box.height > 0)) continue;
      const px = Math.max(box.left, Math.min(x, box.left + box.width));
      const py = Math.max(box.top, Math.min(y, box.top + box.height));
      const distance = Math.hypot(x - px, y - py);
      if (distance > nearest || (hit && distance === nearest)) continue;
      // Respect the full handle at a T junction, including either corner.
      const edge = axis === 'x' ? (x < box.left + box.width / 2 ? 'left' : 'right') :
        axis === 'y' ? (y < box.top + box.height / 2 ? 'top' : 'bottom') : zone(box, px, py);
      if (!edge) continue;
      hit = { to: box.id, edge };
      nearest = distance;
    }
    return hit;
  }

  function mainSide(layout, count) {
    if (layout.startsWith('hero-left-')) return 'left';
    if (layout.startsWith('hero-right-')) return 'right';
    if (/^(hero-top-|film-)/.test(layout)) return 'top';
    if (count === 3 && layout === 'grid-2x2') return 'bottom';
    return null;
  }

  // In a large pane + stacked panes layout, a drop on the long divider
  // means making room between the two sides. Merely changing the order can
  // leave the source in its original slot, especially in a three-pane split.
  function dropPlan(ids, layout, from, to, edge) {
    if (from === to || !ids.includes(from) || !ids.includes(to) || (edge !== 'swap' && !Object.hasOwn(opposite, edge))) return null;
    let next = rearrange(ids, from, to, edge);
    let shape = layout;
    const count = ids.length;
    if (edge !== 'swap') {
      const horizontal = edge === 'left' || edge === 'right';
      const linear = (horizontal ? 'cols-' : 'rows-') + count;
      if (count === 2) {
        if (horizontal && layout === 'rows-2') shape = linear;
        if (!horizontal && layout !== 'rows-2') shape = linear;
      } else if (count === 3 && (layout === 'cols-3' && !horizontal || layout === 'rows-3' && horizontal)) {
        // Reverse an insertion by dropping above/below (or beside) a sibling.
        // The third pane keeps its side, while only the targeted pair stacks.
        const rest = ids.filter(id => id !== from);
        const first = rest[0] !== to;
        const other = first ? rest[0] : rest[1];
        const pair = edge === 'top' || edge === 'left' ? [from, to] : [to, from];
        shape = horizontal ? (first ? 'hero-top-3' : 'grid-2x2') : (first ? 'hero-left-3' : 'hero-right-3');
        next = shape === 'grid-2x2' ? [...pair, other] : [other, ...pair];
      } else {
        const side = mainSide(layout, count);
        const main = side === 'bottom' ? ids.at(-1) : ids[0];
        if (side && from !== main && edge === (to === main ? opposite[side] : side)) {
          const others = ids.filter(id => id !== from && id !== main);
          next = side === 'left' || side === 'top' ? [main, from, ...others] : [...others, from, main];
          shape = linear;
        } else if (side && from === main && edge !== side && edge !== opposite[side]) {
          // The main pane can also be inserted into the secondary stack.
          shape = linear;
        }
      }
    }
    return next === ids && shape === layout ? null : { ids: next, layout: shape };
  }

  // The keyboard menu offers the same unambiguous insertion as a three-pane divider.
  function between(ids, layout, from) {
    const side = mainSide(layout, ids.length);
    if (ids.length !== 3 || !side) return null;
    const main = side === 'bottom' ? ids.at(-1) : ids[0];
    if (from !== main) return dropPlan(ids, layout, from, main, opposite[side]);
    const last = ids.filter(id => id !== main).at(-1);
    return dropPlan(ids, layout, from, last, side === 'left' || side === 'right' ? 'top' : 'left');
  }

  // Host IDs retire after unplug. A changed or ambiguous output must not
  // inherit the position of another monitor just because it reused an ID.
  function key(m) {
    return JSON.stringify([m.name, !!m.isVirtual, m.originX, m.originY, m.width, m.height, m.dpiScalePercent]);
  }

  function parseKey(k) {
    if (typeof k !== 'string') return null;
    try {
      const arr = JSON.parse(k);
      if (!Array.isArray(arr) || arr.length !== 7) return null;
      const [name, isVirtual, originX, originY, width, height, dpiScalePercent] = arr;
      if (typeof name !== 'string' || !Number.isFinite(originX) || !Number.isFinite(originY) ||
          !Number.isFinite(width) || !Number.isFinite(height) || !Number.isFinite(dpiScalePercent)) return null;
      return { name, isVirtual: !!isVirtual, originX, originY, width, height, dpiScalePercent };
    } catch { return null; }
  }

  function geomKey(m, dx = 0, dy = 0) {
    return JSON.stringify([!!m.isVirtual, m.originX + dx, m.originY + dy, m.width, m.height]);
  }

  function desktopOrigin(list) {
    if (!Array.isArray(list) || list.length < 2) return null;
    let minX = Infinity, minY = Infinity;
    for (const m of list) {
      if (!m || !Number.isFinite(m.originX) || !Number.isFinite(m.originY)) return null;
      if (m.originX < minX) minX = m.originX;
      if (m.originY < minY) minY = m.originY;
    }
    return Number.isFinite(minX) && Number.isFinite(minY) ? [minX, minY] : null;
  }

  function savedOrigin(saved, parsedScreens, parsedInv) {
    if (Array.isArray(saved?.origin) && saved.origin.length === 2 &&
        Number.isFinite(saved.origin[0]) && Number.isFinite(saved.origin[1])) return saved.origin;
    if (parsedInv.length >= 2) return desktopOrigin(parsedInv);
    const valid = parsedScreens.filter(Boolean);
    return valid.length >= 2 ? desktopOrigin(valid) : null;
  }

  function uniqueMap(items, toKey) {
    const map = new Map();
    for (const item of items) {
      const k = toKey(item);
      if (k == null) continue;
      map.set(k, map.has(k) ? null : item);
    }
    return map;
  }

  function snapshot(monitors, ids) {
    const byId = new Map(monitors.map(m => [m.id, key(m)]));
    const counts = new Map();
    for (const k of byId.values()) counts.set(k, (counts.get(k) || 0) + 1);
    const valid = [...new Set(ids)].filter(id => byId.has(id));
    // A subset (last visible or active screen) cannot disambiguate a pair
    // that had the same identity before disconnecting.
    const out = { ids: valid, screens: valid.map(id => counts.get(byId.get(id)) === 1 ? byId.get(id) : null) };
    const origin = desktopOrigin(monitors);
    if (origin) { out.origin = origin; out.total = monitors.length; }
    return out;
  }

  // Keep holes until window membership has been remapped. A compacted list
  // would assign a lost monitor's slot to its next surviving neighbour.
  function bindings(monitors, saved, followMoved = true) {
    if (!Array.isArray(saved?.screens) || saved.screens.length > 64 || !Array.isArray(monitors) || !monitors.length) return [];
    const total = saved.screens.length;
    const byExact = uniqueMap(monitors, key);
    const exactCounts = new Map();
    for (const k of saved.screens) if (typeof k === 'string') exactCounts.set(k, (exactCounts.get(k) || 0) + 1);

    // Tier 1: exact (name, isVirtual, originX, originY, width, height, dpiScalePercent) 1:1 unique match.
    const exactBound = new Array(total).fill(null);
    const exactUsed = new Set();
    let exactHits = 0;
    for (let i = 0; i < total; i++) {
      const k = saved.screens[i];
      if (typeof k !== 'string' || exactCounts.get(k) !== 1) continue;
      const m = byExact.get(k);
      if (m && Number.isInteger(m.id) && !exactUsed.has(m.id)) {
        exactBound[i] = m.id;
        exactUsed.add(m.id);
        exactHits++;
      }
    }
    if (exactHits === total && (!Array.isArray(saved.inventory) || saved.inventory.length === total)) return exactBound;

    const parsed = saved.screens.map(parseKey);
    const parsedInv = Array.isArray(saved?.inventory)
      ? saved.inventory.map(entry => typeof entry === 'string' ? parseKey(entry.slice(1)) : null).filter(Boolean)
      : [];
    const prior = parsedInv.length ? parsedInv : parsed.filter(Boolean);
    const count = Number.isInteger(saved.total) ? saved.total : parsedInv.length;
    const complete = prior.length === count && count > 0;
    const oldNames = uniqueMap(prior, m => m.name), newNames = uniqueMap(monitors, m => m.name);
    const kept = prior.every(m => newNames.has(m.name));
    const onlyRemoved = monitors.every(m => oldNames.has(m.name));
    const before = savedOrigin(saved, parsed, parsedInv), after = desktopOrigin(monitors);
    const shift = count === monitors.length && before && after;
    const dx = shift ? after[0] - before[0] : 0, dy = shift ? after[1] - before[1] : 0;
    const oldSlots = uniqueMap(prior, m => geomKey(m));
    const newSlots = uniqueMap(monitors, m => geomKey(m));
    const slot = m => newSlots.get(geomKey(m, dx, dy));
    const stationary = (dx || dy) && !(kept && onlyRemoved) && prior.some(m => {
      const now = newNames.get(m.name);
      return oldNames.get(m.name) && now && geomKey(m) === geomKey(now);
    });
    // Older split presets saved only the selected screens plus the full
    // desktop origin and count. They can still prove a common DISPLAYn shift.
    const uniform = count === monitors.length && !stationary && (complete || (shift && saved.origin)) &&
      prior.every(m => oldSlots.get(geomKey(m)) && slot(m));
    // Match the native reconnect rule: an overlapping set of Windows names
    // can identify other screens unless every DISPLAY number shifted together.
    const number = m => Number(/(?:^|\\)DISPLAY(\d+)$/.exec(m.name)?.[1]);
    let delta;
    const renumbered = uniform && count > 1 &&
      ((complete && !prior.some(m => oldNames.get(m.name) && newNames.has(m.name))) || prior.every(m => {
        const diff = number(slot(m)) - number(m);
        delta ??= diff;
        return diff !== 0 && diff === delta;
      }));

    const used = new Set();
    return parsed.map((old, i) => {
      if (!old || exactCounts.get(saved.screens[i]) !== 1) return null;
      const sameOutput = m => m.name === old.name && !!m.isVirtual === old.isVirtual &&
        m.width === old.width && m.height === old.height;
      const named = newNames.get(old.name);
      let id;
      if (renumbered) {
        id = slot(old)?.id;
      } else if ((followMoved || count !== monitors.length) && complete && (kept || onlyRemoved) && oldNames.get(old.name) && named) {
        if (sameOutput(named)) id = named.id;
      } else {
        // A row of identical panels can slide onto its own old coordinates
        // when one is unplugged. Neither those coordinates nor IDs prove which survived.
        const copies = list => list.reduce((n, m) => n + Number(sameOutput(m)), 0);
        if (!oldNames.get(old.name) && copies(prior) > copies(monitors)) return null;
        id = exactBound[i];
        if (id == null && oldSlots.get(geomKey(old))) {
          const current = uniform || (!complete && shift) ? slot(old) : newSlots.get(geomKey(old));
          if (current && sameOutput(current)) id = current.id;
        }
      }
      if (!Number.isInteger(id) || used.has(id)) return null;
      used.add(id);
      return id;
    });
  }

  function restore(monitors, saved) {
    const bound = bindings(monitors, saved);
    return bound.includes(null) ? bound.filter(id => id != null) : bound;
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

  // Which monitors shared a window: [[1, 2], [3]]. Only saved when windows of both kinds were open.
  function windowGroups(last) {
    const { ids, groups } = last || {};
    if (!Array.isArray(ids) || !Array.isArray(groups) || !groups.every(g => Array.isArray(g) && g.length)) return null;
    const all = groups.flat();
    return all.length === ids.length && new Set(all).size === ids.length && all.every(id => ids.includes(id)) ? groups : null;
  }

  function initial(peer, monitors, preset, saved) {
    const last = preset === 'last' ? saved : null;
    const kind = last?.mode || preset;
    // A saved launch preset cannot assume that a physical swap of display
    // names since the last session was an intentional move of its windows.
    const restored = bindings(monitors, last, false);
    if (last) {
      const incomplete = last.screens !== undefined && (!Array.isArray(last.screens) || !restored.length || restored.includes(null) ||
        restored.length !== last.screens.length || (last.ids?.length && restored.length !== last.ids.length));
      if (!monitors.length || incomplete || last.ids?.length > monitors.length) {
        return { ...primary(monitors), fallback: 'changed' };
      }
    }
    if (kind !== 'split' && kind !== 'allWindows') {
      return restored.length ? { kind: 'primary', ids: [restored[0]] } : primary(monitors);
    }
    // Older preferences carry a mode and count, but no monitor identity.
    const count = Math.min(4, last?.ids?.length || 4);
    const ids = (restored.length ? restored : order(peer, monitors)).slice(0, count);
    const groups = kind === 'allWindows' && restored.length === last?.ids?.length && windowGroups(last);
    if (groups) return { kind, ids, groups: groups.map(g => g.map(id => restored[last.ids.indexOf(id)])) };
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

  /* 분할 방향과 비율: 창마다 다를 수 있어 모니터 묶음별로 남김 (bySet, 최근 것이 뒤).
   * 묶음에 맞는 것이 없으면 이전 버전의 형식대로 모니터 수별(bySize) → 마지막 하나 순으로 찾음 */
  const SETS_MAX = 12; // 모니터 4대로 만들 수 있는 묶음(11개)이 모두 들어감
  const splitSets = saved => (Array.isArray(saved?.bySet) ? saved.bySet.filter(x => x && typeof x === 'object') : []);
  function sameSet(monitors, saved, ids) {
    const known = restore(monitors, saved);
    return known.length === ids.length && known.length === saved.screens.length && ids.every(id => known.includes(id));
  }
  function savedSplit(peer, monitors, ids) {
    const saved = TD.peerSetting(SPLIT_KEY, peer);
    return splitSets(saved).reverse().find(x => sameSet(monitors, x, ids)) || saved?.bySize?.[ids.length] || saved;
  }
  function saveSplit(peer, monitors, ids, split) {
    const saved = TD.peerSetting(SPLIT_KEY, peer);
    const current = { ...split, ...snapshot(monitors, ids) };
    const bySet = [...splitSets(saved).filter(x => !sameSet(monitors, x, ids)), current].slice(-SETS_MAX);
    TD.savePeerSetting(SPLIT_KEY, peer, { ...current, bySize: { ...saved?.bySize, [ids.length]: current }, bySet });
  }

  function remember(peer, monitors, mine, opened) {
    const active = new Set([...mine, ...opened]);
    const ids = order(peer, monitors).filter(id => active.has(id)).slice(0, 4);
    const mode = ids.length > mine.length ? 'allWindows' : mine.length > 1 ? 'split' : 'primary';
    // A window knows only its own monitors, so the grouping of the others comes from what they saved.
    const last = TD.peerSetting(LAST_KEY, peer);
    const groups = [ids.filter(id => mine.includes(id))].filter(g => g.length);
    let rest = ids.filter(id => !mine.includes(id));
    const prior = windowGroups(last) || (last?.mode === 'split' && Array.isArray(last.ids) ? [last.ids] : []);
    if (rest.length > 1 && prior.length) {
      const current = bindings(monitors, last);
      for (const group of prior) {
        const mapped = group.map(id => current[last.ids.indexOf(id)]);
        const own = rest.filter(id => mapped.includes(id));
        if (own.length) groups.push(own);
        rest = rest.filter(id => !own.includes(id));
      }
    }
    groups.push(...rest.map(id => [id]));
    groups.sort((a, b) => ids.indexOf(a[0]) - ids.indexOf(b[0]));
    const mixed = groups.length > 1 && groups.length < ids.length;
    TD.savePeerSetting(LAST_KEY, peer, { mode, ...snapshot(monitors, ids), inventory: inventory(monitors), ...(mixed && { groups }) });
  }

  // A newly opened viewer covers the launcher. Hand the notice to that session
  // before creating its first window, then consume it once in the foreground.
  function notify(peer, sessionId, reason) {
    TD.savePeerSetting(NOTICE_KEY, peer, reason ? { sessionId, reason, until: Date.now() + 60000 } : null);
    return TD.peerSetting(NOTICE_KEY, peer)?.sessionId === sessionId;
  }
  function showNotice(peer, sessionId) {
    const notice = TD.peerSetting(NOTICE_KEY, peer);
    if (!notice || notice.sessionId !== sessionId) return null;
    notify(peer, sessionId, null);
    if (notice.until > Date.now()) {
      TD.toast(TD.t(noticeText(notice.reason)), 'info', { key: 'layout-fallback', ms: 4600 });
      return notice.reason || null;
    }
    return null;
  }
  const noticeText = reason => reason === 'changed'
    ? '모니터 구성이 달라져 기본 배치로 열었습니다'
    : '이전 배치를 불러올 수 없어 기본 배치로 열었습니다';

  TD.layout = {
    ORDER_KEY, SPLIT_KEY, LAST_KEY, zone, rearrange, dropAt, dropPlan, between, snapshot, restore, inventory,
    order, initial, place, replace, reset, savedSplit, saveSplit, remember, notify, showNotice, noticeText,
  };
})();

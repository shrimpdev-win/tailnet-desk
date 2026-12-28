/* 런처 지속 중첩 필터 — 시안 1 (독립 UI 모듈).
 * 전역 네임스페이스: window.TD.launcherFilters = { TIER_RANK, DEFAULTS, normalizeFilter, countActive, filterPeers, mount }
 * - 안 A 4단계 등급 서열: trusted(3) > default(2) > alwaysApprove(1) > blocked(0), viewOnlyOnly 는 독립 불리언 캡
 * - 실시간 AND 중첩 필터: 오프라인 PC가 온라인으로 바뀌면 즉시 목록에 재등장, 진행 중(isBusy) 세션은 항상 보존
 * - 시안 1 UI: 검색창 옆 조용한 [필터 N] 버튼 + 글래스 팝오버 + 활성 시에만 36px 1줄 칩 바(OFF 시 0px)
 * - HTML 문자열 주입 0건 · DOM [style] 속성 0건 · 이모지 0건 · TailnetDesk 1.6px 모노크롬 SVG 사용 */
(function () {
  'use strict';
  const root = typeof window !== 'undefined' ? window : globalThis;
  const TD = (root.TD = root.TD || {});

  const SVG_NS = 'http://www.w3.org/2000/svg';

  const TIER_RANK = Object.freeze({
    trusted: 3,
    default: 2,
    alwaysApprove: 1,
    blocked: 0,
  });

  const TIERS = Object.freeze(['all', 'trusted', 'normal', 'unblocked']);

  const TIER_MIN_RANK = Object.freeze({
    all: 0,
    trusted: 3,
    normal: 2,
    unblocked: 1,
  });

  const DEFAULTS = Object.freeze({
    tier: 'all',
    onlineOnly: false,
    excludeLocked: false,
    viewOnlyOnly: false,
  });

  const TIER_OPTIONS = Object.freeze([
    Object.freeze({ value: 'all', label: '전체' }),
    Object.freeze({ value: 'trusted', label: '신뢰만' }),
    Object.freeze({ value: 'normal', label: '차단·승인 필요 제외' }),
    Object.freeze({ value: 'unblocked', label: '차단 제외' }),
  ]);

  const SWITCH_SPECS = Object.freeze([
    Object.freeze({
      key: 'onlineOnly',
      id: 'lf-sw-online',
      label: '온라인만',
      tip: '오프라인 PC가 켜지면 자동으로 목록에 표시됩니다',
    }),
    Object.freeze({
      key: 'excludeLocked',
      id: 'lf-sw-nolock',
      label: '연결 잠금 제외',
      tip: '연결 잠금이 걸린 PC를 목록에서 숨깁니다',
    }),
    Object.freeze({
      key: 'viewOnlyOnly',
      id: 'lf-sw-viewonly',
      label: '보기 전용만',
      tip: '보기 전용으로 제한된 PC만 표시합니다',
    }),
  ]);

  const FILTER_ICON_PATH = 'M4 6h16M7 12h10M10 18h4';
  const CLOSE_ICON_PATH = 'M6.5 6.5l11 11M17.5 6.5l-11 11';

  function rankOf(tier) {
    if (typeof tier === 'string') {
      if (Object.prototype.hasOwnProperty.call(TIER_RANK, tier)) return TIER_RANK[tier];
      if (tier === 'normal') return TIER_RANK.default;
      if (tier === 'approve') return TIER_RANK.alwaysApprove;
    }
    return TIER_RANK.default;
  }

  /** 저장된/전달된 필터 상태를 안전하게 정규화합니다. */
  function normalizeFilter(raw) {
    const src = raw && typeof raw === 'object' ? raw : {};
    const tier = TIERS.includes(src.tier) ? src.tier : DEFAULTS.tier;
    return {
      tier,
      onlineOnly: !!src.onlineOnly,
      excludeLocked: !!src.excludeLocked,
      viewOnlyOnly: !!src.viewOnlyOnly,
    };
  }

  /** 현재 켜진 필터 조건 개수(0..4)를 반환합니다. */
  function countActive(filter) {
    const f = normalizeFilter(filter);
    let count = 0;
    if (f.tier !== 'all') count += 1;
    if (f.onlineOnly) count += 1;
    if (f.excludeLocked) count += 1;
    if (f.viewOnlyOnly) count += 1;
    return count;
  }

  /**
   * 순수 AND 중첩 필터.
   * - isBusy(peer) 가 true 인 활성/연결 중/수신 세션 PC는 연결 끊기 제어를 잃지 않도록 항상 유지합니다.
   * - 오프라인 PC가 online: true 로 바뀌면 다음 호출에서 즉시 다시 포함됩니다.
   */
  function filterPeers(peers, filter, helpers) {
    if (!Array.isArray(peers)) return [];
    const f = normalizeFilter(filter);
    if (countActive(f) === 0) return peers.slice();

    const h = helpers && typeof helpers === 'object' ? helpers : {};
    const tierOf = typeof h.tierOf === 'function'
      ? h.tierOf
      : (p) => (p ? p.tier || p.inboundPolicy || 'default' : 'default');
    const isLocked = typeof h.isLocked === 'function' ? h.isLocked : (p) => !!(p && p.locked);
    const isViewOnly = typeof h.isViewOnly === 'function' ? h.isViewOnly : (p) => !!(p && p.viewOnly);
    const isBusy = typeof h.isBusy === 'function' ? h.isBusy : (p) => !!(p && p.busy);
    const minRank = TIER_MIN_RANK[f.tier] || 0;

    return peers.filter((peer) => {
      if (!peer) return false;
      if (isBusy(peer)) return true;
      if (f.onlineOnly && !peer.online) return false;
      if (f.tier !== 'all' && rankOf(tierOf(peer)) < minRank) return false;
      if (f.excludeLocked && isLocked(peer)) return false;
      if (f.viewOnlyOnly && !isViewOnly(peer)) return false;
      return true;
    });
  }

  function safeText(value) {
    return TD.safeDisplay ? TD.safeDisplay(value) : String(value == null ? '' : value);
  }

  function createSvg(doc, pathD, className) {
    const svg = doc.createElementNS(SVG_NS, 'svg');
    svg.setAttribute('class', className);
    svg.setAttribute('viewBox', '0 0 24 24');
    svg.setAttribute('aria-hidden', 'true');
    svg.setAttribute('focusable', 'false');
    const path = doc.createElementNS(SVG_NS, 'path');
    path.setAttribute('d', pathD);
    svg.append(path);
    return svg;
  }

  function el(doc, tag, props, children) {
    const node = doc.createElement(tag);
    const p = props || {};
    if (p.class) node.className = p.class;
    if (p.id) node.id = p.id;
    if (p.type) node.type = p.type;
    if (p.text != null) node.textContent = safeText(p.text);
    if (p.hidden) node.hidden = true;
    if (p.attrs) {
      for (const [k, v] of Object.entries(p.attrs)) {
        if (v === false || v == null) continue;
        node.setAttribute(k, v === true ? '' : safeText(v));
      }
    }
    if (p.data) {
      for (const [k, v] of Object.entries(p.data)) {
        node.dataset[k] = safeText(v);
      }
    }
    if (p.on) {
      for (const [k, fn] of Object.entries(p.on)) {
        node.addEventListener(k, fn);
      }
    }
    if (children) {
      for (const child of [].concat(children)) {
        if (child == null || child === false) continue;
        node.append(typeof child === 'string' ? doc.createTextNode(safeText(child)) : child);
      }
    }
    return node;
  }

  function tierLabelKey(tier) {
    const found = TIER_OPTIONS.find((item) => item.value === tier);
    return found ? found.label : '전체';
  }

  function activeChipsFor(filter, tr) {
    const chips = [];
    if (filter.onlineOnly) chips.push({ key: 'onlineOnly', label: tr('온라인만') });
    if (filter.tier !== 'all') chips.push({ key: 'tier', label: tr(tierLabelKey(filter.tier)) });
    if (filter.excludeLocked) chips.push({ key: 'excludeLocked', label: tr('연결 잠금 제외') });
    if (filter.viewOnlyOnly) chips.push({ key: 'viewOnlyOnly', label: tr('보기 전용만') });
    return chips;
  }

  /**
   * 시안 1 필터 UI를 마운트합니다.
   * @param {object} opts
   * @param {Element} opts.toolsHost 탑바 도구 영역(.td-tools 또는 전용 래퍼)
   * @param {Element} opts.stripHost 활성 1줄 칩 바가 삽입될 컨테이너
   * @param {() => object} opts.getFilter 현재 영속 필터 상태 조회
   * @param {(next: object) => void} opts.onChange 필터 변경 콜백
   * @param {(s: string, vars?: object) => string} [opts.t] 다국어 번역 함수
   */
  function mount(opts) {
    const o = opts || {};
    const toolsHost = o.toolsHost;
    const stripHost = o.stripHost;
    if (!toolsHost || !stripHost) {
      throw new Error('TD.launcherFilters.mount requires toolsHost and stripHost');
    }
    const doc = toolsHost.ownerDocument || root.document;
    const win = (doc && doc.defaultView) || root;
    const tr = typeof o.t === 'function' ? o.t : (TD.t || ((s) => s));
    const getFilter = typeof o.getFilter === 'function' ? o.getFilter : () => DEFAULTS;
    const onChange = typeof o.onChange === 'function' ? o.onChange : () => {};

    let popOpen = false;
    let destroyed = false;
    let lastFilter = normalizeFilter(getFilter());
    let lastExternal = { ...lastFilter };
    let lastChipSig = '';

    // 1. 트리거 버튼 [필터 N] + 팝오버 앵커
    const btnLabel = el(doc, 'span', { class: 'lf-btn-label', text: tr('필터') });
    const countBadge = el(doc, 'span', { class: 'lf-cnt', id: 'lf-cnt', hidden: true, attrs: { 'aria-hidden': 'true' } });
    const button = el(doc, 'button', {
      class: 'lf-btn',
      id: 'lf-btn',
      type: 'button',
      attrs: {
        'aria-haspopup': 'dialog',
        'aria-expanded': 'false',
        'aria-controls': 'lf-pop',
        'aria-label': tr('PC 목록 필터'),
        'data-tip': tr('PC 목록 필터'),
      },
      on: {
        click: (e) => {
          e.stopPropagation();
          setOpen(!popOpen, !e.detail);
        },
      },
    }, [createSvg(doc, FILTER_ICON_PATH, 'lf-ico lf-ico-sm'), btnLabel, countBadge]);

    // 2. 모노크롬 글래스 팝오버 (4단계 등급 + 3종 스위치)
    const tierTitle = el(doc, 'span', { text: tr('수신 규칙') });
    const tierHint = el(doc, 'span', { class: 'lf-pop-hint', text: tr('자동 저장') });
    const tierButtons = new Map();
    const tierGrid = el(doc, 'div', {
      class: 'lf-tier-grid',
      attrs: { role: 'group', 'aria-label': tr('수신 규칙') },
    }, TIER_OPTIONS.map((opt) => {
      const b = el(doc, 'button', {
        class: 'lf-tier-opt',
        type: 'button',
        text: tr(opt.label),
        data: { tier: opt.value },
        attrs: { 'aria-pressed': 'false' },
        on: {
          click: () => updateFilter({ tier: opt.value }),
        },
      });
      tierButtons.set(opt.value, b);
      return b;
    }));

    const switchControls = new Map();
    const switchesBox = el(doc, 'div', { class: 'lf-switches' }, SWITCH_SPECS.map((spec) => {
      const labelId = spec.id + '-lbl';
      const lbl = el(doc, 'span', {
        class: 'lf-pop-lbl',
        id: labelId,
        text: tr(spec.label),
        attrs: { 'data-tip': tr(spec.tip) },
        on: {
          click: () => toggleSwitch(spec.key),
        },
      });
      const sw = el(doc, 'button', {
        class: 'lf-sw',
        id: spec.id,
        type: 'button',
        attrs: {
          role: 'switch',
          'aria-checked': 'false',
          'aria-labelledby': labelId,
          'data-tip': tr(spec.tip),
        },
        on: {
          click: () => toggleSwitch(spec.key),
        },
      }, [el(doc, 'span', { class: 'lf-trk', attrs: { 'aria-hidden': 'true' } })]);
      switchControls.set(spec.key, { spec, lbl, sw });
      return el(doc, 'div', { class: 'lf-pop-row' }, [lbl, sw]);
    }));

    const popover = el(doc, 'div', {
      class: 'lf-pop',
      id: 'lf-pop',
      hidden: true,
      attrs: { role: 'dialog', 'aria-label': tr('PC 목록 필터') },
    }, [
      el(doc, 'div', { class: 'lf-pop-sec' }, [
        el(doc, 'div', { class: 'lf-pop-head' }, [tierTitle, tierHint]),
        tierGrid,
      ]),
      el(doc, 'div', { class: 'lf-pop-div', attrs: { role: 'separator' } }),
      switchesBox,
    ]);

    const anchor = el(doc, 'div', { class: 'lf-anchor', id: 'lf-anchor' }, [button, popover]);
    const searchBox = toolsHost.querySelector ? toolsHost.querySelector('.td-find') : null;
    if (searchBox && typeof searchBox.after === 'function') searchBox.after(anchor);
    else toolsHost.append(anchor);

    // 3. 활성 1줄 칩 바 (36px · 활성 0개면 hidden → 0px)
    const chipsBox = el(doc, 'div', { class: 'lf-chips', id: 'lf-chips' });
    const clearButton = el(doc, 'button', {
      class: 'lf-clear',
      id: 'lf-clear',
      type: 'button',
      text: tr('필터 해제'),
      on: {
        click: () => reset(true),
      },
    });
    const strip = el(doc, 'div', {
      class: 'lf-strip',
      id: 'lf-strip',
      hidden: true,
      attrs: { role: 'region', 'aria-label': tr('활성 필터') },
    }, [chipsBox, clearButton]);
    stripHost.append(strip);

    function sameFilter(a, b) {
      return a.tier === b.tier
        && a.onlineOnly === b.onlineOnly
        && a.excludeLocked === b.excludeLocked
        && a.viewOnlyOnly === b.viewOnlyOnly;
    }

    function current() {
      const ext = normalizeFilter(getFilter());
      if (!sameFilter(ext, lastExternal)) {
        lastExternal = ext;
        lastFilter = ext;
      }
      return lastFilter;
    }

    function emit(next) {
      const normalized = normalizeFilter(next);
      lastFilter = normalized;
      onChange({ ...normalized });
      const after = normalizeFilter(getFilter());
      if (!sameFilter(after, lastExternal)) {
        lastExternal = after;
        lastFilter = after;
      }
      sync(lastFilter);
      return lastFilter;
    }

    function updateFilter(patch) {
      const cur = current();
      return emit({ ...cur, ...patch });
    }

    function toggleSwitch(key) {
      const cur = current();
      return emit({ ...cur, [key]: !cur[key] });
    }

    function removeChip(key, keyboard) {
      const cur = current();
      const next = key === 'tier' ? { ...cur, tier: 'all' } : { ...cur, [key]: false };
      emit(next);
      if (keyboard) {
        const nextRm = chipsBox.querySelector ? chipsBox.querySelector('.lf-chip-rm') : null;
        if (nextRm && typeof nextRm.focus === 'function') nextRm.focus({ preventScroll: true });
        else if (typeof button.focus === 'function') button.focus({ preventScroll: true });
      }
    }

    function reset(refocus) {
      const next = emit({ ...DEFAULTS });
      if (refocus && typeof button.focus === 'function') button.focus({ preventScroll: true });
      return next;
    }

    function alignPopover() {
      if (typeof button.getBoundingClientRect !== 'function') return;
      const rect = button.getBoundingClientRect();
      const width = popover.offsetWidth || 316;
      if (!rect || !(rect.right > 0) || rect.right >= width) delete popover.dataset.align;
      else popover.dataset.align = rect.left + width <= win.innerWidth ? 'left' : 'window';
    }

    function setOpen(next, focusFirst) {
      if (destroyed) return;
      const open = !!next;
      if (popOpen === open) return;
      popOpen = open;
      popover.hidden = !popOpen;
      button.setAttribute('aria-expanded', String(popOpen));
      button.classList.toggle('is-active', popOpen || countActive(lastFilter) > 0);
      if (popOpen) {
        alignPopover();
        if (focusFirst) {
          const first = popover.querySelector && popover.querySelector('[aria-pressed="true"], button');
          if (first && typeof first.focus === 'function') first.focus({ preventScroll: true });
        }
      }
    }

    function close(restoreFocus) {
      const wasOpen = popOpen;
      setOpen(false, false);
      if (wasOpen && restoreFocus && typeof button.focus === 'function') {
        button.focus({ preventScroll: true });
      }
    }

    function sync(overrideFilter) {
      if (destroyed) return;
      const f = overrideFilter ? normalizeFilter(overrideFilter) : current();
      lastFilter = f;
      const active = countActive(f);

      // 다국어 문자열 동기화
      btnLabel.textContent = tr('필터');
      tierTitle.textContent = tr('수신 규칙');
      tierHint.textContent = tr('자동 저장');
      clearButton.textContent = tr('필터 해제');
      popover.setAttribute('aria-label', tr('PC 목록 필터'));
      tierGrid.setAttribute('aria-label', tr('수신 규칙'));
      strip.setAttribute('aria-label', tr('활성 필터'));

      // 트리거 배지 & 접근성 레이블
      countBadge.textContent = String(active);
      countBadge.hidden = active === 0;
      button.classList.toggle('is-active', active > 0 || popOpen);
      button.setAttribute('aria-expanded', String(popOpen));
      button.setAttribute('aria-label', active > 0 ? tr('PC 목록 필터') + ' (' + active + ')' : tr('PC 목록 필터'));
      button.dataset.tip = active > 0 ? tr('PC 목록 필터') + ' · ' + active : tr('PC 목록 필터');

      // 등급 4버튼 상태
      for (const opt of TIER_OPTIONS) {
        const b = tierButtons.get(opt.value);
        if (!b) continue;
        b.textContent = tr(opt.label);
        b.setAttribute('aria-pressed', String(f.tier === opt.value));
      }

      // 스위치 3종 상태
      for (const { spec, lbl, sw } of switchControls.values()) {
        const labelText = tr(spec.label);
        const tipText = tr(spec.tip);
        lbl.textContent = labelText;
        lbl.dataset.tip = tipText;
        sw.dataset.tip = tipText;
        sw.setAttribute('aria-checked', String(!!f[spec.key]));
      }

      // 활성 1줄 칩 바 (활성 0개면 hidden → 세로 0px)
      strip.hidden = active === 0;
      const chips = activeChipsFor(f, tr);
      const sig = chips.map((c) => c.key + ':' + c.label).join('|');
      if (sig !== lastChipSig) {
        lastChipSig = sig;
        const nodes = chips.map((chip) => el(doc, 'span', { class: 'lf-chip', data: { chip: chip.key } }, [
          el(doc, 'span', { class: 'lf-chip-text', text: chip.label }),
          el(doc, 'button', {
            class: 'lf-chip-rm',
            type: 'button',
            data: { rm: chip.key },
            attrs: { 'aria-label': chip.label + ' ' + tr('해제') },
            on: {
              click: (e) => removeChip(chip.key, !e.detail),
            },
          }, [createSvg(doc, CLOSE_ICON_PATH, 'lf-ico lf-ico-xs')]),
        ]));
        chipsBox.replaceChildren(...nodes);
      }
    }

    function onDocumentPointerDown(e) {
      if (!popOpen) return;
      if (anchor.contains && anchor.contains(e.target)) return;
      close(false);
    }

    function onDocumentKeyDown(e) {
      if (!popOpen || e.key !== 'Escape') return;
      if (typeof e.preventDefault === 'function') e.preventDefault();
      if (typeof e.stopPropagation === 'function') e.stopPropagation();
      close(true);
    }

    function onWindowResize() {
      if (popOpen) alignPopover();
    }

    if (doc.addEventListener) {
      doc.addEventListener('pointerdown', onDocumentPointerDown, true);
      doc.addEventListener('keydown', onDocumentKeyDown, true);
    }
    if (win.addEventListener) {
      win.addEventListener('resize', onWindowResize);
    }

    sync(lastFilter);

    function destroy() {
      if (destroyed) return;
      destroyed = true;
      popOpen = false;
      if (doc.removeEventListener) {
        doc.removeEventListener('pointerdown', onDocumentPointerDown, true);
        doc.removeEventListener('keydown', onDocumentKeyDown, true);
      }
      if (win.removeEventListener) {
        win.removeEventListener('resize', onWindowResize);
      }
      if (anchor.remove) anchor.remove();
      if (strip.remove) strip.remove();
    }

    return {
      sync,
      open: () => setOpen(true, false),
      close,
      isOpen: () => popOpen,
      reset: () => reset(false),
      destroy,
      elements: {
        anchor,
        button,
        popover,
        strip,
        chips: chipsBox,
        clearButton,
      },
    };
  }

  const api = Object.freeze({
    TIER_RANK,
    TIERS,
    TIER_MIN_RANK,
    DEFAULTS,
    normalizeFilter,
    countActive,
    filterPeers,
    mount,
  });

  TD.launcherFilters = api;
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
})();

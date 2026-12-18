/* Remote viewer with event-driven frame reads and per-pane input routing.
 * #b-file opens the local file manager. #b-snap controls magnetic snapping.
 *             tailnet://desktop-state → UAC 보류(desktopHeld: 연결 유지 · 픽셀 지움 · 입력 차단) / 0모니터(waitingDisplay: 가상 모니터 추가) ·
 *             uipiBlocked 안내 · 세션의 모니터 목록 변화 즉시 반영 · 원격 VDD 추가/제거 · PC 별칭 제목
 * · 연결 대기 카드: 200ms 뒤 등장(--mat-sheet) · 5s wake / retry · [연결 끊기] 항상
 * · 상단 1줄 프로스트 글래스 툴바 = 화면 · 모니터 · 제어 전부 (이탈 350ms 즉각 수축, 캔버스 클릭 0ms)
 * v0.3
 * · #7 스플릿: .stage > .panes.n1~n4 > .pane[data-mon] — 패널마다 캔버스 · 디코더 · 맞춤/1:1 · norm(e, pane) 가 정확한 monitorId 전송
 *   창의 모니터 집합은 set_window_monitors 로 창을 부수지 않고 바꿈 (§10.5 · 창 레이블 viewer-<sid>-w<n>)
 * · #9 재연결: reconnecting(n/5) 카드는 창을 유지 · 복구되면 토스트 · disconnected 면 [다시 연결] [창 닫기]
 * · #10 FPS: 최근 64프레임 링 버퍼 · 1.2초 넘게 새 프레임이 없으면 "대기" · 목표 FPS 로 상한
 * · #12 툴바 편집(#b-custom) · #14 파일 전송 카드 · #15 클립보드 팝오버 · #5 4개 언어
 * v1.1
 * · 원격 해상도(#b-res · #res-pop): 지원 모드 목록 · 내 화면에 맞추기 · 원본 복원 → 바꾼 뒤 #res-confirm 에서 15초 안에 [유지] / [되돌리기]
 * · 호스트 화면 가리기(#b-curtain): 원격 PC 의 실제 모니터를 가림 — 호스트가 허용했을 때만 · 호스트가 풀면 이유를 알림
 * · 호스트의 화면 공유 일시 중지(tailnet://host-privacy-changed): 픽셀 지움 · 입력 차단 · 전용 카드, 연결은 유지 */
(function () {
  'use strict';
  const TD = window.TD;
  const { $, h, ipc } = { $: TD.$, h: TD.h, ipc: TD.ipc };
  const t = TD.t;
  const P = TD.params();
  const sessionId = P.get('sessionId') || '';
  const midParam = P.get('monitorId');
  const stage = $('#stage'), panesEl = $('#panes');

  const QUALITY = [
    { value: 'sharpText', label: '선명 30', fps: 30, tip: '선명한 텍스트 · 30fps' },
    { value: 'balanced', label: '균형 60', fps: 60, tip: '균형 · 60fps' },
    { value: 'lowBandwidth', label: '저대역 24', fps: 24, tip: '저대역폭 · 24fps' },
    { value: 'auto', label: '자동', fps: 60, tip: '지연에 맞춰 자동' },
  ];
  /* #12 숨길 수 있는 툴바 항목 (상태 칩 · 모니터 · 편집 · 끊기는 항상 고정) */
  const ITEMS = [
    ['split', '#b-split', 'split', '스플릿 보기'], ['popout', '#b-pop', 'popout', '새 창으로 분리'], ['move', '#b-move', 'window', '창 옮기기'],
    ['quality', '#b-q', 'quality', '화질'], ['displayMode', '#b-res', 'sliders', '원격 해상도'], ['scale', '#b-scale', 'scale-fit', '배율'], ['clipboard', '#b-clip', 'clipboard', '클립보드'],
    ['file', '#b-file', 'folder', '파일 관리'], ['actions', '#b-actions', 'drawer', '빠른 액션'], ['magnet', '#b-snap', 'magnet', '자석 모드'],
    ['viewOnly', '#b-mode', 'eye', '보기 전용'], ['hostCurtain', '#b-curtain', 'eye-off', '호스트 화면 가리기'], ['fullscreen', '#b-full', 'fullscreen', '전체화면'],
    ['keyframe', '#b-key', 'keyframe', '화면 새로고침'], ['sas', '#b-sas', 'shield', 'Ctrl+Alt+Del'],
  ];
  const POPS = { split: ['#b-split', '#split-pop'], popout: ['#b-pop', '#popout-pop'], vdd: ['#b-vadd', '#vdd-pop'], q: ['#b-q', '#pop'], res: ['#b-res', '#res-pop'], help: [null, '#hpop'], clip: ['#b-clip', '#clpop'], custom: ['#b-custom', '#cpop'] };
  const MOVE_INTERVAL_MS = 8; // ~120Hz 마우스 이동 스로틀
  const RETRACT_MS = 350; // 영역 이탈 → 수축 시작 (페이드 140ms 포함 총 ≤ 490ms)
  const IDLE_MS = 1200; // 새 프레임이 없으면 "대기"
  const FT_N = 64; // FPS 링 버퍼
  const RECONNECT_KEY = 'td.reconnect';
  // Poll recovery. A failing stream ends only after FAIL_LIMIT_MS without one good reply.
  const FAIL_LIMIT_MS = 10000, RETRY_MIN_MS = 50, RETRY_MAX_MS = 1000, POLL_TIMEOUT_MS = 4000;
  const CLOSE_FAILED_MS = 10000, IPC_RELOAD_KEY = 'td.ipcFallbackReload';
  const S = {
    info: null, winIds: [], activeMid: midParam != null && /^\d+$/.test(midParam) ? Number(midParam) : null, openIds: [],
    scale: 'fit', fullscreen: false, ended: false, reconnecting: false, gotFrame: false,
    ft: new Float64Array(FT_N), fti: 0, lastFrameAt: 0, path: null, latency: null,
    inputGen: 0, pressed: new Set(), buttons: new Map(), pop: null,
    move: { last: 0, timer: null, queued: null },
    hidden: TD.DEFAULT_HIDDEN, clipSync: true, clipBusy: false, clipLast: null, cardSpec: null, keyAsked: new Map(),
    clickOnly: false, clickOnlyBusy: false,
    // v0.4
    desktop: null, frameGen: 0, controllable: true,
    ipcFallback: false,
    display: 'ready', uipi: false, epoch: 0, aliases: {}, snap: true, snapBusy: false, vddBusy: false, vddPreset: '1080p',
    // v1.1: 호스트가 화면 공유를 멈춤(privacyPaused) · 호스트 화면 가리기(curtain: 호스트가 알려 준 상태만 믿음)
    privacyPaused: false, privacyEpoch: 0,
    curtain: { active: false, allowed: false, reason: null, busy: false },
  };
  /* v1.1 원격 해상도: data = 마지막으로 받은 모드 목록(mid 별 1개) · pending = 유지/되돌리기를 기다리는 변경(이 창이 요청한 것만)
   * seen/queue = 커맨드 응답과 같은 내용의 이벤트를 한 번만 처리하기 위한 서명 · 대기열 */
  const R = { mid: null, data: null, loading: false, error: '', token: 0, busy: false, pending: null, timer: 0, grace: 0, lastRequest: new Map(), hasOriginal: new Map(), seen: [], queue: [] };
  /* §11.4 별칭 우선 제목 (원래 이름은 툴팁) */
  const peerTitle = () => { if (!S.info) return ''; const a = S.aliases[S.info.peerId]; return TD.safeDisplay(typeof a === 'string' && a.trim() ? a.trim() : S.info.peerName); };
  // QA/진단용 읽기 전용 카운터
  const stats = { eventPulls: 0, backupPulls: 0, movesMerged: 0, wheelsMerged: 0, framesDrawn: 0, movesSent: 0, lastRetractMs: null, localShortcuts: 0, lastMove: null };
  TD.viewerStats = stats;

  /* ---------- 상태 카드: 대기(200ms 뒤 등장) · 재연결 · 종료 · 오류 — spec 함수로 그려 언어를 바꾸면 다시 그림 ---------- */
  let waitTimer = 0, clipAgoTimer = 0, chipTimer = 0, pingTimer = 0, watchdogTimer = 0;
  function stopTimers() {
    clearTimeout(waitTimer); waitTimer = 0;
    clearInterval(clipAgoTimer); clipAgoTimer = 0;
    clearInterval(chipTimer); chipTimer = 0;
    clearInterval(pingTimer); pingTimer = 0;
    clearTimeout(watchdogTimer); watchdogTimer = 0;
  }
  function card(spec) {
    S.cardSpec = spec || null;
    clearTimeout(waitTimer);
    drawCard();
  }
  function drawCard() {
    const el = $('#card');
    const o = S.cardSpec ? S.cardSpec() : null;
    el.hidden = !o;
    stage.classList.toggle('dim', !!(o && o.dim));
    if (!o) return;
    el.className = 'vcard' + (o.spin ? ' wait' : '') + (o.cls ? ' ' + o.cls : '');
    $('#card-title').textContent = TD.safeDisplay(o.title);
    $('#card-sub').textContent = TD.safeDisplay(o.sub || '');
    $('#card-sub').hidden = !o.sub;
    $('#card-hint').textContent = TD.safeDisplay(o.hint || '');
    $('#card-hint').hidden = !o.hint;
    $('#card-spin').hidden = !o.spin;
    $('#card-actions').replaceChildren(...(o.actions || []).map((f) => f()));
  }
  const closeBtn = () => h('button', { class: 'btn dlg', type: 'button', text: t('창 닫기'), on: { click: () => closeWindow() } });
  const discBtn = () => h('button', { class: 'btn ghost', type: 'button', text: t('연결 끊기'), on: { click: () => disconnect() } });
  const againBtn = () => h('button', { class: 'btn dlg primary', type: 'button', text: t('다시 연결'), on: { click: () => reconnect() } });
  function waitCard() {
    let retry = false;
    const name = () => (S.info ? peerTitle() : t('원격 PC'));
    card(() => ({
      title: t('{name}에 연결 중', { name: name() }), spin: true, sub: t('첫 화면을 받고 있어요…'),
      hint: retry ? t('조금 더 걸리고 있어요. 상대 PC가 잠금 화면을 준비 중이거나 네트워크가 느릴 수 있습니다.') : '',
      actions: retry ? [() => h('button', { class: 'btn primary', type: 'button', id: 'wake-display', text: t('화면 깨우기 / 다시 요청'), on: { click: () => { requestKey(true); TD.toast(t('화면을 다시 요청했습니다')); } } }), discBtn] : [discBtn],
    }));
    waitTimer = setTimeout(() => { if (S.gotFrame || S.ended) return; retry = true; drawCard(); }, 5000);
  }
  const activePane = () => panes.get(S.activeMid) || panes.values().next().value || null;
  const focusCanvas = () => { const p = activePane(); if (p && document.activeElement !== p.canvas) p.canvas.focus({ preventScroll: true }); };

  /* ---------- 상단 툴바: 진입 즉시 · 이탈 350ms · 캔버스 클릭 0ms ---------- */
  const ov = $('#ov'), tb = $('#tb'), pop = $('#pop'), handle = $('#handle');
  const OV = { open: false, t: null, inside: false, kb: false, leaveAt: 0, block: false };
  const CLICK_KEY = 'td.toolbarClickOnly';
  let clickRevision = 0;
  function applyClickOnly(enabled) {
    if (enabled !== S.clickOnly) OV.inside = OV.block = false;
    S.clickOnly = enabled;
    ov.classList.toggle('click-only', enabled);
    if (enabled) {
      clearTimeout(OV.t); OV.t = null; OV.leaveAt = 0;
      OV.inside = OV.block = false;
    }
    syncClickSwitch();
  }
  function rememberClickOnly(enabled) {
    try { localStorage.setItem(CLICK_KEY, String(enabled)); } catch (e) { /* Optional cache. */ }
  }
  async function setClickOnly(next) {
    if (S.clickOnlyBusy) return;
    const previous = S.clickOnly, revision = ++clickRevision;
    S.clickOnlyBusy = true;
    applyClickOnly(next);
    try {
      const saved = await ipc.setToolbarClickOnly(next);
      if (revision === clickRevision) {
        const value = saved?.toolbarClickOnly ?? next;
        applyClickOnly(value);
        rememberClickOnly(value);
      }
    } catch (e) {
      if (revision === clickRevision) applyClickOnly(previous);
      TD.toast(t('툴바 설정을 저장하지 못했습니다') + ' · ' + ipc.errText(e), 'err', { key: 'toolbar' });
    } finally {
      S.clickOnlyBusy = false;
      syncClickSwitch();
    }
  }
  function setOv(open, snap) {
    OV.open = open;
    if (open) renderChip();
    handle.setAttribute('aria-expanded', String(open));
    ov.classList.toggle('snap', !!snap);
    ov.classList.toggle('idle', !open);
    tb.inert = !open;
    toolbarTools.refresh();
    if (!open) {
      if (S.pop) setPop(null);
      OV.kb = false;
      if (OV.leaveAt) { stats.lastRetractMs = Math.round(performance.now() - OV.leaveAt); OV.leaveAt = 0; }
      if (ov.contains(document.activeElement)) focusCanvas();
    }
  }
  function ovEnter() { clearTimeout(OV.t); OV.t = null; OV.leaveAt = 0; if (!OV.open) setOv(true); }
  function ovLeave() { if (S.clickOnly || toolbarTools.pinned() || !OV.open || OV.t) return; OV.leaveAt = performance.now(); OV.t = setTimeout(ovTry, RETRACT_MS); }
  const ovHeld = () => TD.monitorMenu.active() || !!S.pop || !!ov.querySelector(':focus-visible') || (OV.kb && ov.contains(document.activeElement)) || TD.dialogOpen();
  function ovTry() {
    OV.t = null;
    if (S.clickOnly || toolbarTools.pinned() || toolbarTools.dragging() || OV.inside || ovHeld()) { OV.leaveAt = 0; return; }
    setOv(false);
  }
  function ovRecheck() { if (OV.open && !OV.inside) ovLeave(); }
  function ovSnapClose() { clearTimeout(OV.t); OV.t = null; OV.leaveAt = 0; if (OV.open) setOv(false, true); }
  function toggleToolbar(keyboard) {
    if (OV.open) { OV.block = true; setOv(false); return; }
    OV.kb = keyboard;
    ovEnter();
    if (keyboard) tb.querySelector('.ib:not([hidden]):not(#b-collapse)')?.focus();
  }
  // Only the actual folded button may expand the toolbar. The viewport edge belongs to the desktop.
  document.addEventListener('pointermove', (e) => {
    if (S.clickOnly || e.pointerType !== 'mouse' || S.buttons.size || e.buttons || paneDrag || drag || toolbarTools.dragging() ||
        picker.active() || TD.monitorMenu.active() || TD.dialogOpen()) return;
    const inside = OV.open ? ov.contains(e.target) : handle.contains(e.target);
    if (!inside) OV.block = false;
    if (inside === OV.inside) return;
    OV.inside = inside;
    if (inside) { if (!OV.block) ovEnter(); } else ovLeave();
  }, { passive: true });
  document.documentElement.addEventListener('pointerleave', () => { OV.inside = false; OV.block = false; ovLeave(); });
  ov.addEventListener('focusout', () => setTimeout(() => { if (!ov.contains(document.activeElement)) { OV.kb = false; ovRecheck(); } }, 0));
  ov.addEventListener('keydown', (e) => {
    if ((e.key === 'ArrowRight' || e.key === 'ArrowLeft') && tb.contains(document.activeElement)) {
      const items = Array.from(tb.querySelectorAll('.ib, .chip, .mseg button')).filter((x) => !x.disabled && x.offsetParent !== null);
      const i = items.indexOf(document.activeElement);
      if (i < 0) return;
      e.preventDefault();
      items[(i + (e.key === 'ArrowRight' ? 1 : items.length - 1)) % items.length].focus();
    }
  });

  const hpop = $('#hpop'), clpop = $('#clpop'), cpop = $('#cpop');
  function popButton(kind) {
    const selector = POPS[kind][0];
    const button = selector && $(selector);
    return button && !button.hidden ? button : $('#b-custom');
  }
  function setPop(kind, byUser = true) {
    if (kind) dropHeld();
    const previous = S.pop;
    S.pop = kind;
    for (const [k, [btn, box]] of Object.entries(POPS)) {
      if (btn) $(btn).setAttribute('aria-expanded', String(kind === k));
      $(box).hidden = kind !== k;
    }
    if (previous === 'help' && kind !== 'help') shortcutEditor.closed();
    if (!kind) { toolbarTools.refresh(); ovRecheck(); return; }
    if (kind === 'q') renderPop();
    else if (kind === 'help') renderHelp();
    else if (kind === 'clip') renderClip();
    else if (kind === 'custom') renderCustom();
    else if (kind === 'split') renderSplit();
    else if (kind === 'popout') renderPopout();
    else if (kind === 'vdd') renderVdd();
    else if (kind === 'res') loadModes();
    ovEnter();
    toolbarTools.refresh();
    const first = $(POPS[kind][1]).querySelector('[aria-checked="true"], button:not(:disabled)');
    if (first && byUser && (kind === 'help' || OV.kb || !ov.contains(document.activeElement))) first.focus({ preventScroll: true });
  }
  const togglePop = (k) => () => setPop(S.pop === k ? null : k);
  $('#b-q').addEventListener('click', togglePop('q'));
  $('#b-custom').addEventListener('click', togglePop('custom'));
  // The transfer window stays open alongside the desktop and other tools.
  const fileCard = $('#fcard'), fileButton = $('#b-file');
  function openFiles(byUser) {
    if (byUser) {
      dropHeld();
      if (S.pop) setPop(null);
    }
    if (fileCard.hidden) {
      fileCard.hidden = false;
      fileButton.setAttribute('aria-expanded', 'true');
      fileManager.opened(byUser);
    }
    if (byUser) fileCard.querySelector('[aria-selected="true"]').focus({ preventScroll: true });
    ovRecheck();
  }
  function closeFiles(refocus) {
    if (fileCard.hidden) return;
    fileCard.hidden = true;
    fileButton.setAttribute('aria-expanded', 'false');
    fileManager.closed();
    if (refocus && OV.open) (fileButton.hidden ? $('#b-custom') : fileButton).focus({ preventScroll: true });
    else if (refocus) focusCanvas();
  }
  fileButton.addEventListener('click', () => fileCard.hidden ? openFiles(true) : closeFiles(true));
  function renderHelp() {
    shortcutEditor.open();
  }
  function renderPop() {
    const i = S.info; if (!i || S.pop !== 'q') return;
    const focused = pop.contains(document.activeElement) ? document.activeElement.dataset.v : null;
    $('#pop-lbl').textContent = t('화질');
    pop.setAttribute('aria-label', t('화질 / FPS'));
    $('#pop-opts').replaceChildren(...QUALITY.map((q) => h('button', { type: 'button', text: t(q.label), data: { v: q.value }, attrs: { role: 'menuitemradio', 'aria-checked': String(q.value === i.quality), 'data-tip': t(q.tip), 'data-tip-pos': 'bottom' }, on: { click: () => setQuality(q.value) } })));
    if (focused) { const el = Array.from(pop.querySelectorAll('button')).find((b) => b.dataset.v === focused); if (el) el.focus(); }
  }
  document.addEventListener('pointerdown', (e) => {
    if (!S.pop) return;
    if (!popButton(S.pop).contains(e.target) && !$(POPS[S.pop][1]).contains(e.target)) setPop(null);
  });
  ov.addEventListener('keydown', (e) => {
    if (!['vdd', 'popout', 'split', 'res'].includes(S.pop) || !['ArrowDown', 'ArrowUp'].includes(e.key)) return;
    const items = Array.from($(POPS[S.pop][1]).querySelectorAll('button:enabled'));
    if (!items.length) return;
    e.preventDefault();
    const i = items.indexOf(document.activeElement);
    items[(i + (e.key === 'ArrowDown' ? 1 : i < 0 ? 0 : -1) + items.length) % items.length].focus();
  });

  /* ---------- #12 툴바 편집 ---------- */
  // Keep the combined control if either legacy button was visible.
  const toolbarItems = list => list.filter(id => id !== 'fileList' && (id !== 'file' || list.includes('fileList')));
  function applyHidden(list) {
    S.hidden = (Array.isArray(list) ? list : TD.DEFAULT_HIDDEN).filter((x) => ITEMS.some((it) => it[0] === x));
    for (const [id, sel] of ITEMS) $(sel).hidden = S.hidden.includes(id);
    // 빈 묶음 앞 구분선 숨김
    let any = false;
    for (const el of Array.from(tb.children)) {
      if (el.classList.contains('tsep')) { el.hidden = !any; any = false; continue; }
      if (!el.hidden) any = true;
    }
    if (S.pop === 'custom') renderCustom();
  }
  let pendingItems = null, writingItems = false;
  async function saveHidden(list) {
    let previous = S.hidden;
    pendingItems = list;
    applyHidden(list);
    if (writingItems) return;
    writingItems = true;
    try {
      while (pendingItems) {
        const target = pendingItems;
        pendingItems = null;
        // Preserve one file manager and the list-only shortcut on older clients.
        const stored = [...target, 'help'];
        if (target.includes('file')) stored.push('fileList');
        try {
          const saved = await ipc.updateViewerToolbar(stored);
          previous = saved?.hiddenToolbarItems ? toolbarItems(saved.hiddenToolbarItems) : target;
          if (!pendingItems) applyHidden(previous);
        } catch (e) {
          if (pendingItems) continue;
          applyHidden(previous);
          TD.toast(t('툴바 설정을 저장하지 못했습니다') + ' · ' + ipc.errText(e), 'err', { key: 'toolbar' });
        }
      }
    } finally { writingItems = false; }
  }
  function syncClickSwitch() {
    for (const button of TD.$$('#custom-click-only, #rail-click-only')) {
      button.setAttribute('aria-checked', String(S.clickOnly));
      button.setAttribute('aria-disabled', String(S.clickOnlyBusy));
      button.setAttribute('aria-busy', String(S.clickOnlyBusy));
    }
  }
  function sharedRailSettings() {
    const label = t('클릭으로만 열기');
    const button = TD.switchBtn(S.clickOnly, label, setClickOnly, { id: 'rail-click-only' });
    button.setAttribute('aria-describedby', 'rail-click-desc');
    button.setAttribute('aria-disabled', String(S.clickOnlyBusy));
    return [
      h('div', { class: 'cp-mode' }, [
        h('div', {}, [h('strong', { text: label }), h('p', { id: 'rail-click-desc', text: t('툴바 · 빠른 액션 공통') })]), button,
      ]),
      toolbarTools.transparencyControl('rail'),
    ];
  }
  function runItem(selector) {
    // Delegate to the original command, including its permission and capability checks.
    const button = $(selector);
    const keyboard = OV.kb || document.activeElement?.matches(':focus-visible');
    setPop(null);
    if (keyboard) {
      OV.kb = true;
      (button.hidden ? $('#b-custom') : button).focus({ preventScroll: true });
    } else focusCanvas();
    button.click();
  }
  /* v1.1 호스트 제어 두 항목은 같은 목록 안의 별도 행(.cp-host) — .cp-row 는 v1.0 의 13개 항목 집합을 그대로 가리킵니다 */
  const HOST_ITEMS = new Set(['displayMode', 'hostCurtain']);
  function visibilityRow([id, selector, icon]) {
    return h('div', { class: HOST_ITEMS.has(id) ? 'cp-host' : 'cp-row', data: { item: id } }, [
      h('button', { type: 'button', class: 'cp-it', data: { v: id },
        on: { click: () => runItem(selector) } }, [TD.icon(icon, true), h('span', { class: 'ell' })]),
      h('button', { type: 'button', class: 'cp-visibility',
        attrs: { 'aria-controls': selector.slice(1) },
        on: { click: () => saveHidden(S.hidden.includes(id) ? S.hidden.filter(x => x !== id) : [...S.hidden, id]) } },
      [TD.icon('eye', true)]),
    ]);
  }
  function renderCustom() {
    const clickLabel = t('클릭으로만 열기');
    // Keep interactive nodes mounted across preference broadcasts and language changes.
    let clickSwitch = $('#custom-click-only', cpop);
    if (!clickSwitch) {
      clickSwitch = TD.switchBtn(S.clickOnly, clickLabel, setClickOnly, { id: 'custom-click-only' });
      clickSwitch.setAttribute('aria-describedby', 'click-only-desc');
      const list = h('div', { class: 'cp-list', attrs: { role: 'group' } }, ITEMS.map(visibilityRow));
      const help = h('button', { type: 'button', class: 'cp-it cp-help', data: { v: 'help' },
        attrs: { 'aria-haspopup': 'dialog', 'aria-controls': 'hpop' },
        on: { click: () => setPop('help') } }, [TD.icon('help', true), h('span', { class: 'ell' })]);
      cpop.append(
        h('div', { class: 'pp-h' }, [h('strong')]),
        h('div', { class: 'cp-body' }, [
          h('div', { class: 'cp-settings' }, [
            h('div', { class: 'cp-mode' }, [
              h('div', {}, [h('strong'), h('p', { id: 'click-only-desc' })]), clickSwitch,
            ]),
          ]),
          h('div', { class: 'cp-items' }, [list]),
        ]),
        h('div', { class: 'pp-f' }, [help, h('button', { class: 'btn ghost sm', type: 'button', on: { click: () => saveHidden(TD.DEFAULT_HIDDEN) } })]),
      );
    }
    syncClickSwitch();
    clickSwitch.setAttribute('aria-label', clickLabel);
    $('.pp-h strong', cpop).textContent = t('툴바 편집');
    $('.cp-mode strong', cpop).textContent = clickLabel;
    $('.cp-list', cpop).setAttribute('aria-label', t('툴바에 표시할 버튼'));
    $('.cp-help .ell', cpop).textContent = t('단축키');
    cpop.querySelectorAll('.cp-row, .cp-host').forEach((row) => {
      const [id, , , label] = ITEMS.find((it) => it[0] === row.dataset.item);
      const name = label === 'Ctrl+Alt+Del' ? label : t(label);
      const visible = !S.hidden.includes(id);
      const eye = $('.cp-visibility', row);
      $('.ell', row).textContent = name;
      eye.setAttribute('aria-pressed', String(visible));
      eye.setAttribute('aria-label', t('툴바에 {name} 표시', { name }));
      eye.dataset.tip = t(visible ? '툴바에서 숨기기' : '툴바에 표시');
      TD.setIcon(eye, visible ? 'eye' : 'eye-off');
    });
    const reset = $('.pp-f .btn', cpop);
    reset.textContent = t('기본값 복원');
    const defaults = S.hidden.length === TD.DEFAULT_HIDDEN.length && TD.DEFAULT_HIDDEN.every(id => S.hidden.includes(id));
    if (defaults && document.activeElement === reset) clickSwitch.focus({ preventScroll: true });
    reset.disabled = defaults;
    toolbarTools.settings(cpop);
  }
  cpop.addEventListener('keydown', (e) => {
    if (!e.target.matches('.cp-it, .cp-visibility')) return;
    if (e.key === 'ArrowLeft' || e.key === 'ArrowRight') {
      const next = e.key === 'ArrowRight' ? e.target.nextElementSibling : e.target.previousElementSibling;
      if (next?.matches('.cp-it:not(.cp-help), .cp-visibility')) { e.preventDefault(); next.focus(); }
      return;
    }
    if (e.key !== 'ArrowDown' && e.key !== 'ArrowUp') return;
    const items = Array.from(cpop.querySelectorAll(e.target.matches('.cp-visibility') ? '.cp-visibility' : '.cp-it'));
    const i = items.indexOf(e.target);
    e.preventDefault();
    items[(i + (e.key === 'ArrowDown' ? 1 : items.length - 1)) % items.length].focus();
  });

  /* ---------- #15 클립보드 팝오버 (Rust 가 로컬 클립보드를 직접 읽고 씀 — navigator.clipboard 0건) ---------- */
  const fmtSize = (b) => (b >= 1073741824 ? (b / 1073741824).toFixed(1) + ' GB' : b >= 1048576 ? (b / 1048576).toFixed(b >= 10485760 ? 0 : 1) + ' MB' : b >= 1024 ? Math.max(1, Math.round(b / 1024)) + ' KB' : b + ' B');
  function clipSummary(c) {
    if (!c) return '';
    const preview = c.preview ? TD.safeDisplay(String(c.preview).slice(0, 40)) : '';
    const what = c.kind === 'image' ? t('이미지 {w}×{h}', { w: c.width || '?', h: c.height || '?' }) + ' · ' + fmtSize(c.bytes || 0) : t('텍스트') + ' · ' + fmtSize(c.bytes || 0) + (preview ? ' · “' + preview + '”' : '');
    return what;
  }
  function ago(at) {
    const s = Math.max(0, Math.round((Date.now() - at) / 1000));
    return s < 10 ? t('방금') : s < 60 ? t('{n}초 전', { n: s }) : t('{n}분 전', { n: Math.floor(s / 60) });
  }
  function renderClip() {
    if (S.pop !== 'clip') return;
    const viewOnly = !!(S.info && S.info.viewOnly);
    const focusedId = clpop.contains(document.activeElement) ? document.activeElement.id : null;
    const sw = TD.switchBtn(S.clipSync, t('자동 동기화 (텍스트 · 이미지)'), (on) => setClipSync(on), { id: 'clip-sync', disabled: S.clipBusy || S.ended });
    if (S.clipBusy) sw.setAttribute('aria-busy', 'true');
    const c = S.clipLast;
    clpop.replaceChildren(
      h('div', { class: 'pp-h' }, [h('strong', { text: t('클립보드') })]),
      h('div', { class: 'pp-row' }, [h('span', { class: 'grow', text: t('자동 동기화 (텍스트 · 이미지)') }), sw]),
      h('div', { class: 'pp-btns' }, [
        h('button', { class: 'btn sm', id: 'clip-push', type: 'button', disabled: viewOnly || S.ended, attrs: { 'data-tip': viewOnly ? t('보기 전용 연결에서는 보낼 수 없습니다') : t('이 PC에서 복사한 텍스트 · 이미지를 원격 PC로') }, on: { click: () => clipAct('push') } }, [TD.icon('upload', true), t('내 클립보드 보내기')]),
        h('button', { class: 'btn sm', id: 'clip-pull', type: 'button', disabled: S.ended, attrs: { 'data-tip': t('원격 PC에서 복사한 내용을 이 PC 클립보드로') }, on: { click: () => clipAct('pull') } }, [TD.icon('download', true), t('원격 클립보드 가져오기')]),
      ]),
      h('div', { class: 'pp-last', attrs: { 'aria-live': 'polite' } }, c
        ? [TD.icon(c.direction === 'send' ? 'upload' : 'download', true), h('span', { class: 'pp-last-k', text: c.direction === 'send' ? t('보냄') : t('받음') }), h('span', { class: 'ell grow', text: clipSummary(c), attrs: { 'data-tip': clipSummary(c) } }), h('span', { class: 'pp-ago', text: ago(c.at) })]
        : [TD.icon('clipboard', true), h('span', { class: 'ell grow muted', text: t('아직 주고받은 내용이 없습니다') })]),
    );
    if (focusedId) { const el = clpop.querySelector('#' + focusedId); if (el && !el.disabled) el.focus(); }
  }
  $('#b-clip').addEventListener('click', guardDisabled($('#b-clip'), togglePop('clip')));
  let clipRevision = 0;
  let globalClipDefault = null;
  function receiveClipSync(enabled) {
    if (S.clipBusy || typeof enabled !== 'boolean') return;
    clipRevision += 1;
    S.clipSync = enabled;
    syncClipBtn();
    if (S.pop === 'clip') renderClip();
  }
  function adoptClipDefault(enabled) {
    const previous = globalClipDefault;
    globalClipDefault = enabled;
    // Only the transition to off revokes existing sessions. Other edits repeat the default.
    if (enabled || previous === false || S.clipBusy) return;
    const checkWindow = previous === null && S.clipSync;
    const rev = ++clipRevision;
    S.clipSync = false;
    // The first broadcast can describe an already disabled default with a session override.
    if (checkWindow) ipc.getUiPreferences().then((prefs) => {
      if (rev === clipRevision) receiveClipSync(prefs.clipboardAutoSync);
    }).catch(() => {}); // Keep the conservative off state if the read fails.
  }
  async function setClipSync(on) {
    if (S.clipBusy) return;
    clipRevision += 1;
    const prev = S.clipSync;
    S.clipSync = on; S.clipBusy = true; renderClip();
    try { await ipc.setClipboardSync(sessionId, on); TD.toast(on ? t('클립보드 자동 동기화 켜짐') : t('클립보드 자동 동기화 꺼짐'), 'ok', { key: 'clip-sync' }); }
    catch (e) { S.clipSync = prev; TD.toast(t('클립보드 동기화를 바꾸지 못했습니다') + ' · ' + ipc.errText(e), 'err', { key: 'clip-sync' }); }
    S.clipBusy = false; renderClip();
    syncClipBtn();
  }
  async function clipAct(kind) {
    if (!canTransfer()) return;
    const btn = $(kind === 'push' ? '#clip-push' : '#clip-pull');
    if (btn) { btn.disabled = true; btn.setAttribute('aria-busy', 'true'); }
    try {
      const ok = kind === 'push' ? await ipc.clipboardPush(sessionId) : await ipc.clipboardPull(sessionId);
      if (ok === false) TD.toast(kind === 'push' ? t('보낼 클립보드 내용이 없습니다') : t('원격 클립보드가 비어 있습니다'), 'warn', { key: 'clip' });
      else TD.toast(kind === 'push' ? t('내 클립보드를 보냈습니다') : t('원격 클립보드를 가져왔습니다 · 바로 붙여넣을 수 있습니다'), 'ok', { key: 'clip' });
    } catch (e) { TD.toast(ipc.errText(e), TD.i18n.code(ipc.rawErr(e)) === 'clipboard.empty' ? 'warn' : 'err', { key: 'clip' }); }
    renderClip();
  }
  function syncClipBtn() {
    const b = $('#b-clip');
    b.classList.toggle('off', !S.clipSync);
    if (!canTransfer()) {
      setDisabled(b, true, transferHint('클립보드 · 원격 화면 대기 중'), '');
      return;
    }
    b.removeAttribute('aria-disabled');
    b.dataset.tip = t('클립보드') + ' · ' + (S.clipSync ? t('자동 동기화 켜짐') : t('자동 동기화 꺼짐'));
  }
  clipAgoTimer = setInterval(() => { if (S.pop === 'clip' && S.clipLast) { const a = clpop.querySelector('.pp-ago'); if (a) a.textContent = ago(S.clipLast.at); } }, 5000);

  /* ---------- 패널(스플릿) ---------- */
  const panes = new Map(); // monitorId → pane
  let seedPane = panesEl.querySelector('.pane');
  const mons = () => (S.info && S.info.monitors) || [];
  const monById = (id) => mons().find((m) => m.id === id);
  function monNumber(m) {
    return mons().findIndex(x => x.id === m.id) + 1;
  }
  function monLabel(m) {
    if (!m) return '?';
    const n = monNumber(m);
    return m.isVirtual ? 'VDD ' + n : String(n);
  }
  function monName(m) {
    if (!m) return '';
    const n = monNumber(m);
    return t(m.isVirtual ? '가상 모니터 {n}' : '모니터 {n}', { n });
  }
  const multiWin = () => !!(S.info && Array.isArray(S.info.capabilities) && S.info.capabilities.includes('multiMonitorStream'));
  const inWin = (id) => S.winIds.includes(id);
  let winGen = 0, pendingWinIds = null, detaching = false, monitorTail = Promise.resolve();
  let refreshing = false, refreshPending = false;
  let awaitingSnapshot = true, recoverySelection = null, snapshotFailures = 0;
  const targetIds = () => pendingWinIds || S.winIds;
  const elsewhere = (id) => !inWin(id) && !targetIds().includes(id) && S.openIds.includes(id);
  const isSplit = () => S.winIds.length > 1;
  // The fit rectangle can change without a canvas resize when panes swap places.
  function invalidateRects() { for (const p of panes.values()) p.rect = null; }
  const canvasBounds = new ResizeObserver(invalidateRects);
  window.addEventListener('scroll', invalidateRects, { capture: true, passive: true });
  function makePane(mid) {
    let el = seedPane;
    seedPane = null;
    if (!el) el = h('div', { class: 'pane' });
    let cv = el.querySelector('canvas');
    if (!cv) { cv = h('canvas', { class: 'rc', attrs: { width: '1280', height: '720', tabindex: '-1', 'aria-roledescription': t('원격 데스크톱') } }); el.append(cv); }
    const tag = h('button', { class: 'ptag', type: 'button' });
    const more = h('button', { class: 'ptag-more', type: 'button', attrs: { 'aria-haspopup': 'menu', 'aria-expanded': 'false' } }, [TD.icon('more', true)]);
    const badge = h('div', { class: 'pane-badge' }, [tag, more]);
    el.append(badge);
    el.dataset.mon = String(mid);
    el.classList.add('waiting');
    const pane = { mid, el, canvas: cv, ctx: cv.getContext('2d', { alpha: false }), tag, more, badge, h264: null, gotFrame: false, pulling: false, pendingPull: 0, lastRead: 0, failures: 0, failSince: 0, failGen: 0, retryAt: 0, needsBaseline: false };
    canvasBounds.observe(cv);
    syncActualSize(pane);
    bindPane(pane);
    bindPaneTag(pane);
    return pane;
  }
  function removePane(p) {
    if (p.h264) { p.h264.close(); p.h264 = null; }
    canvasBounds.unobserve(p.canvas);
    p.el.remove();
    // Only for panes that are gone: a rearranged pane keeps its canvas and pixels.
    p.canvas.width = 0;
    p.canvas.height = 0;
  }
  function layoutPanes(ids) {
    TD.monitorMenu.close(false);
    orderRevision++;
    cancelPaneDrag();
    finishDrag();
    const want = Array.from(new Set(ids)).filter(id => monById(id)).slice(0, 4);
    if (!want.length) {
      // 0모니터(§11.3): 창은 유지하고 화면만 비움 → waitingDisplay 카드
      if (!mons().length) {
        for (const p of panes.values()) { clearPane(p); removePane(p); }
        panes.clear(); S.keyAsked.clear(); S.winIds = []; S.gotFrame = false; installLayout(); stage.classList.remove('split');
      }
      return;
    }
    for (const [mid, p] of panes) if (!want.includes(mid)) { S.keyAsked.delete(mid); removePane(p); panes.delete(mid); }
    const added = want.filter(mid => !panes.has(mid));
    for (const mid of added) panes.set(mid, makePane(mid));
    // A keyframe request refreshes the whole subscription, including new panes.
    if (added.length) requestKey(true);
    panesEl.className = 'panes n' + want.length;
    panesEl.replaceChildren(...want.map((mid) => panes.get(mid).el));
    S.winIds = want;
    if (!want.includes(S.activeMid)) S.activeMid = want[0];
    S.gotFrame = want.some((mid) => panes.get(mid).gotFrame);
    stage.classList.toggle('split', want.length > 1);
    installLayout();
    renderPanes();
    try { const q = new URLSearchParams(location.search); q.set('monitorId', String(S.activeMid)); history.replaceState(null, '', '?' + q.toString()); } catch (e) { /* file:// 등 */ }
  }
  function renderPanes() {
    const n = S.winIds.length;
    for (const p of panes.values()) {
      const m = monById(p.mid);
      const on = p.mid === S.activeMid;
      p.el.classList.toggle('active', on);
      const label = m ? monLabel(m) + ' · ' + m.width + '×' + m.height : '';
      const tip = isSplit() ? t('분할선에 놓아 끼우기 · 중앙에 놓아 교환 · 더블클릭으로 주 영역과 교체') : t('모니터 메뉴');
      p.badge.hidden = !isSplit();
      p.more.dataset.tip = t('모니터 메뉴');
      p.more.setAttribute('aria-label', monName(m) + ' · ' + p.more.dataset.tip);
      p.tag.dataset.tip = tip;
      p.tag.setAttribute('aria-label', label + ' · ' + tip);
      p.tag.setAttribute('aria-pressed', String(on));
      p.tag.replaceChildren(TD.icon(isSplit() ? 'grip' : 'monitor', true), h('span', { class: 'ptag-dot' }), h('span', { class: 'ell', text: label }));
      p.canvas.tabIndex = on ? 0 : -1;
      p.canvas.setAttribute('aria-label', n > 1 ? t('원격 화면 · {mon}', { mon: monName(m) }) + (on ? ' · ' + t('키보드 입력 대상') : '') : t('원격 화면'));
      p.canvas.setAttribute('aria-roledescription', t('원격 데스크톱'));
    }
  }
  function setActive(mid) {
    if (!panes.has(mid) || S.activeMid === mid) return;
    S.activeMid = mid;
    if (S.info) S.info.activeMonitorId = mid;
    renderPanes(); renderSeg(); renderMoveButton(); syncChipTip(); setTitle();
  }
  const ghost = $('#pane-drag-ghost');
  const dropGuide = h('div', { class: 'pane-drop-guide', hidden: true, attrs: { 'aria-hidden': 'true' } });
  stage.append(dropGuide);
  let paneDrag = null;
  let orderRevision = 0;
  function reorder(ids, active, { offerUndo = true, choice = template, restore = null } = {}) {
    if (pendingWinIds || detaching || drag || paneDrag || S.ended || S.reconnecting || ids.length !== S.winIds.length ||
        !S.winIds.every(id => ids.includes(id)) || (choice === template && ids.every((id, i) => S.winIds[i] === id))) return;
    const old = S.winIds, wasActive = S.activeMid;
    const previous = { offerUndo: false, choice: template, restore: { ...ratios } };
    // Keep streams and canvases alive, even when inserting a new row or column.
    const end = panesEl.querySelector('.split-sash');
    for (const id of ids) panesEl.insertBefore(panes.get(id).el, end);
    S.winIds = ids;
    invalidateRects();
    TD.layout.place(S.info.peerId, mons(), ids);
    S.activeMid = active;
    if (choice !== template) installLayout(choice, restore);
    else saveSplit();
    const revision = ++orderRevision;
    rememberLayout(); renderPanes(); renderSeg(); setTitle();
    focusCanvas();
    if (offerUndo) TD.toast(t('화면 배치를 변경했습니다'), 'ok', { key: 'reorder', action: {
      label: t('실행 취소'), run: () => { if (revision === orderRevision) reorder(old, wasActive, previous); },
    } });
  }
  function swapPaneSlots(from, to) {
    reorder(TD.layout.rearrange(S.winIds, from, to, 'swap'), from);
  }
  function applyPaneDrop(from, plan) {
    const choice = layouts[plan.ids.length].find(item => item[0] === plan.layout);
    if (choice) reorder(plan.ids, from, { choice });
  }
  function clearPaneTarget(d) {
    d.target?.classList.remove('drop-target');
    d.target?.removeAttribute('data-edge');
    dropGuide.hidden = true;
  }
  function cancelPaneDrag() {
    const d = paneDrag;
    if (!d) return;
    paneDrag = null;
    if (d.frame) { cancelAnimationFrame(d.frame); d.frame = 0; }
    d.source.el.classList.remove('drag-source');
    clearPaneTarget(d);
    ghost.hidden = true;
    ghost.replaceChildren();
    const tag = d.source.tag;
    if (tag.hasPointerCapture(d.id)) tag.releasePointerCapture(d.id);
  }
  function previewPaneDrop(d, hit) {
    const from = d.source.mid;
    const plan = hit && TD.layout.dropPlan(S.winIds, template[0], from, hit.to, hit.edge);
    const target = plan ? panes.get(hit.to).el : null;
    const edge = plan ? hit.edge : null;
    if (d.target === target && d.edge === edge) return;
    clearPaneTarget(d);
    Object.assign(d, { target, edge, plan });
    const ids = plan?.ids || S.winIds;
    const layout = plan?.layout || template[0];
    const mini = h('span', { class: 'split-mini', data: { layout, count: ids.length } },
      ids.map(id => h('span', { class: id === from ? 'inserted' : '', text: monNumber(monById(id)) })));
    let action = t('현재 위치');
    if (target) {
      target.dataset.edge = edge;
      target.classList.add('drop-target');
      const full = layout !== template[0] && /^(cols|rows)-/.test(layout);
      const middle = full && ids[0] !== from && ids.at(-1) !== from;
      action = t(middle ? '사이에 넣기' : edge === 'swap' ? '서로 교환' :
        edge === 'left' || edge === 'top' ? '앞에 넣기' : '뒤에 넣기');
      const box = d.boxes.find(b => b.id === hit.to);
      // This guide is not a descendant of a possibly scrolled 1:1 canvas.
      const vertical = edge === 'left' || edge === 'right';
      const x = full && !vertical ? 0 : box.left, y = full && vertical ? 0 : box.top;
      const width = full && !vertical ? innerWidth : box.width;
      const height = full && vertical ? innerHeight : box.height;
      dropGuide.style.setProperty('--drop-x', x + 'px');
      dropGuide.style.setProperty('--drop-y', y + 'px');
      dropGuide.style.setProperty('--drop-w', width + 'px');
      dropGuide.style.setProperty('--drop-h', height + 'px');
      dropGuide.dataset.edge = edge;
      dropGuide.hidden = false;
    }
    ghost.replaceChildren(mini, h('span', { class: 'drag-caption' },
      [h('strong', { text: monName(monById(from)) }), h('span', { text: action })]));
  }
  function applyPaneDrag(d) {
    d.frame = 0;
    if (paneDrag !== d || !d.last) return;
    const { x, y } = d.last;
    const under = document.elementFromPoint(x, y);
    const axis = under?.closest('.split-sash')?.dataset.axis?.[0];
    const hit = panesEl.contains(under) && TD.layout.dropAt(d.boxes, d.source.mid, x, y, axis);
    previewPaneDrop(d, hit);
    ghost.style.setProperty('--drag-x', x + 'px');
    ghost.style.setProperty('--drag-y', y + 'px');
    ghost.classList.toggle('flip-x', x > innerWidth - 238);
    ghost.classList.toggle('flip-y', y > innerHeight - 98);
    if (ghost.hidden) ghost.hidden = false;
  }
  function movePaneDrag(e, immediate = false) {
    const d = paneDrag;
    if (!d || d.id !== e.pointerId) return;
    e.stopPropagation();
    if (!d.moving) {
      if (Math.hypot(e.clientX - d.x, e.clientY - d.y) < 6) return;
      d.moving = true;
      TD.tooltip.hide();
      d.source.el.classList.add('drag-source');
      d.boxes = S.winIds.map(id => {
        const { left, top, width, height } = panes.get(id).el.getBoundingClientRect();
        return { id, left, top, width, height };
      });
    }
    d.last = { x: e.clientX, y: e.clientY };
    if (immediate) {
      if (d.frame) { cancelAnimationFrame(d.frame); d.frame = 0; }
      applyPaneDrag(d);
      return;
    }
    if (!d.frame) d.frame = requestAnimationFrame(() => applyPaneDrag(d));
  }
  function openPaneMenu(p, anchor = p.more) {
    if (S.buttons.size || paneDrag || drag || pendingWinIds || detaching || S.ended || S.reconnecting) return;
    setPop(null);
    releaseAll();
    const id = p.mid, i = S.winIds.indexOf(id), menu = [];
    const add = (key, icon, label, run, reason = '') => menu.push({ id: key, icon, label, run, disabled: !!reason, reason });
    add('move', 'window', t('창 옮기기'), () => showWindowMove(id), moveBlock(id));
    const reason = !multiWin() ? t('이 PC는 모니터별 창 미지원') :
      !isSplit() && (!freeMonitors().length || S.openIds.length >= 4) ? t('이 창에 남겨 둘 화면이 없습니다') : '';
    add('detach', 'popout', t('새 창으로 분리'), () => detachMonitor(id), reason);
    const others = mons().filter(m => elsewhere(m.id));
    if (multiWin() && others.length) {
      add('join', 'split', t('다시 합치기'), () => {
        if (others.length === 1) joinMonitor(id, others[0].id);
        else chooseScreen(t('합칠 창을 선택하세요'), others, anchor => joinMonitor(id, anchor));
      });
    }
    if (isSplit()) {
      if (i) add('main', 'switch', t('주 영역과 교환'), () => swapPaneSlots(id, S.winIds[0]));
      if (i) add('before', 'arrow-up', t('한 칸 앞으로'), () => swapPaneSlots(id, S.winIds[i - 1]));
      if (i < S.winIds.length - 1) add('after', 'arrow-down', t('한 칸 뒤로'), () => swapPaneSlots(id, S.winIds[i + 1]));
      const plan = TD.layout.between(S.winIds, template[0], id);
      if (plan) add('between', 'split', t('사이에 넣기'), () => applyPaneDrop(id, plan));
    }
    TD.monitorMenu.open(anchor, monName(monById(id)), menu, e => K.swallow.add(resolveCode(e)));
  }
  function bindPaneTag(p) {
    const tag = p.tag;
    tag.addEventListener('pointerdown', e => {
      e.stopPropagation(); e.preventDefault();
      if (!isSplit() || !e.isPrimary || e.button !== 0 || drag || paneDrag || pendingWinIds || detaching ||
          S.buttons.size || S.ended || S.reconnecting || TD.dialogOpen() || picker.active()) return;
      dropHeld();
      clearTimeout(S.move.timer); S.move.timer = null; S.move.queued = null;
      setPop(null);
      tag.setPointerCapture(e.pointerId);
      paneDrag = { source: p, id: e.pointerId, x: e.clientX, y: e.clientY, moving: false, target: null };
    });
    tag.addEventListener('pointermove', movePaneDrag);
    tag.addEventListener('pointerup', e => {
      if (paneDrag?.id !== e.pointerId || paneDrag.source !== p) return;
      movePaneDrag(e, true);
      const { plan, moving } = paneDrag;
      cancelPaneDrag();
      if (plan) applyPaneDrop(p.mid, plan);
      else if (!moving) { setActive(p.mid); focusCanvas(); }
    });
    for (const event of ['pointercancel', 'lostpointercapture']) tag.addEventListener(event, e => {
      if (paneDrag?.id === e.pointerId && paneDrag.source === p) cancelPaneDrag();
    });
    tag.addEventListener('dblclick', e => {
      e.preventDefault(); e.stopPropagation();
      if (isSplit()) swapPaneSlots(p.mid, S.winIds[0]);
    });
    tag.addEventListener('click', e => {
      if (!e.detail) { setActive(p.mid); focusCanvas(); }
    });
    p.badge.addEventListener('contextmenu', e => { e.preventDefault(); e.stopPropagation(); openPaneMenu(p); });
    p.badge.addEventListener('keydown', e => {
      if (e.key === 'ContextMenu' || (e.shiftKey && e.key === 'F10')) {
        e.preventDefault(); e.stopPropagation(); openPaneMenu(p);
      }
    });
    p.more.addEventListener('click', () => openPaneMenu(p));
  }
  window.addEventListener('blur', cancelPaneDrag);
  window.addEventListener('resize', cancelPaneDrag);
  // Handle Escape before a tooltip or a focused separator consumes it.
  window.addEventListener('keydown', e => {
    if (S.pop === 'help' && shortcutEditor.record(e)) {
      e.preventDefault(); e.stopImmediatePropagation();
      K.swallow.add(resolveCode(e));
      return;
    }
    if (S.pop === 'split' && e.key === 'Enter' && !e.ctrlKey && !e.shiftKey && !e.altKey && !e.metaKey &&
        !e.isComposing && !TD.dialogOpen() && !TD.monitorMenu.active() && !picker.active()) {
      e.preventDefault();
      e.stopImmediatePropagation();
      K.swallow.add(resolveCode(e));
      if (!e.repeat) closeSplitEditor();
      return;
    }
    if (e.key !== 'Escape' || e.ctrlKey || e.shiftKey || e.altKey || e.metaKey ||
        TD.dialogOpen() || TD.monitorMenu.active() || picker.active() || toolbarTools.dragging()) return;
    if (paneDrag) cancelPaneDrag();
    else if (e.repeat && K.swallow.has(resolveCode(e))) {
      e.preventDefault(); e.stopPropagation(); return;
    } else if (!drag && S.pop && !$('#qa-dock').contains(e.target) && $('#rail-pop').hidden) {
      const back = popButton(S.pop);
      setPop(null);
      if (!OV.open) focusCanvas();
      else back.focus({ preventScroll: true });
    } else if (!drag && !fileCard.hidden && fileCard.contains(e.target)) {
      closeFiles(true);
    } else if (!drag && R.pending && $('#res-confirm').contains(e.target)) {
      if (!e.repeat) resolveConfirm(false);
    } else if ((isCanvas(e.target) || e.target === document.body) && localAction(e)) return;
    else if (OV.open && !drag && (S.clickOnly || ov.contains(e.target)) && !$('#qa-dock').contains(e.target) &&
      !$('#qa-dock.open[data-mode="drawer"]') && $('#rail-pop').hidden) ovSnapClose();
    else return;
    K.swallow.add(resolveCode(e));
    TD.tooltip.hide();
    e.preventDefault();
    e.stopPropagation();
  }, true);
  function rememberLayout() {
    if (!S.info || !S.winIds.length || S.ended || S.reconnecting) return;
    TD.layout.remember(S.info.peerId, mons(), S.winIds, S.openIds);
  }

  /* ---------- 모니터: 1·2·3·VDD 세그먼트 · 스플릿 · 새 창 분리 ---------- */
  function renderSeg() {
    const seg = $('#mseg');
    const ms = mons();
    seg.hidden = ms.length < 2;
    const split = isSplit();
    seg.setAttribute('role', split ? 'group' : 'radiogroup');
    updateMonitorLabel(seg, split);
    const focused = seg.contains(document.activeElement) ? document.activeElement.dataset.mid : null;
    seg.replaceChildren(...ms.map((m) => {
      const lbl = monLabel(m), away = elsewhere(m.id), mine = targetIds().includes(m.id);
      const details = [monName(m), m.width + '×' + m.height, t(m.isPrimary ? '주 모니터' : '보조 모니터')];
      if (m.isVirtual) details.push(t(S.info.managedVirtualIds?.includes(m.id) ? 'TailnetDesk 관리' : '관리 대상 아님'));
      if (away) details.push(t('다른 창에 열림'));
      const name = details.join(' · ');
      const current = !split && m.id === S.activeMid && panes.has(m.id);
      const tip = name + (split && !away ? '\n' + t(mine ? '누르면 스플릿에서 뺌' : '누르면 스플릿에 추가') : current ? '\n' + t('모니터 메뉴') : '');
      const attrs = split ? { 'aria-pressed': String(mine) } : { role: 'radio', 'aria-checked': String(m.id === S.activeMid) };
      Object.assign(attrs, { 'aria-label': name, 'data-tip': tip, 'data-tip-pos': 'bottom' });
      const on = { click: () => pickMonitor(m.id) };
      if (current) {
        const show = e => {
          e.preventDefault(); e.stopPropagation();
          const pane = panes.get(m.id);
          if (pane && !isSplit()) openPaneMenu(pane, e.currentTarget);
        };
        Object.assign(attrs, { 'aria-haspopup': 'menu', 'aria-expanded': 'false' });
        on.click = on.contextmenu = show;
        on.keydown = e => { if (e.key === 'ContextMenu' || (e.shiftKey && e.key === 'F10')) show(e); };
      }
      return h('button', { type: 'button', disabled: detaching || (split && away), class: (away ? 'away' : '') + (split && m.id === S.activeMid ? ' cur' : ''), text: lbl, data: { mid: m.id }, attrs, on });
    }));
    if (focused) { const el = Array.from(seg.children).find((b) => b.dataset.mid === focused); if (el) el.focus(); }
    // 스플릿 버튼
    const bs = $('#b-split');
    bs.setAttribute('aria-pressed', String(split));
    if (ms.length < 2) setDisabled(bs, true, t('모니터가 1개'), '');
    else if (!multiWin()) setDisabled(bs, true, t('이 PC는 여러 모니터 동시 보기 미지원'), '');
    else setDisabled(bs, false, '', t('배치 변경'));
    bs.setAttribute('aria-label', t('배치 변경'));
    if (S.pop === 'split') {
      if (ms.length < 2 || !multiWin()) setPop(null);
      else renderSplit();
    }
    // 새 창 분리
    const bp = $('#b-pop');
    const n = S.openIds.length;
    const old = bp.querySelector('.cnt'); if (old) old.remove();
    if (n > S.winIds.length) bp.append(h('span', { class: 'cnt', text: String(n), attrs: { 'aria-hidden': 'true' } }));
    bp.setAttribute('aria-haspopup', 'dialog');
    if (ms.length < 2) setDisabled(bp, true, t('모니터가 1개'), '');
    else if (!multiWin()) setDisabled(bp, true, t('이 PC는 모니터별 창 미지원'), '');
    else setDisabled(bp, false, '', t('새 창으로 분리'));
    bp.setAttribute('aria-label', t('새 창으로 분리'));
    if (S.pop === 'popout') {
      if (ms.length < 2 || !multiWin()) setPop(null);
      else renderPopout();
    }
    renderVddBtns();
  }
  const VDD_REASONS = {
    notInstalled: '원격 PC에 MttVDD 드라이버가 설치되어 있지 않습니다 · 원격 PC 설정 › 시스템·VDD에서 설치하세요',
    policyDisabled: "원격 PC에서 '원격에서 가상 화면 추가/제거 허용'이 꺼져 있습니다 · 원격 PC 설정 › 시스템·VDD에서 켜 주세요",
    noFreeSlot: '원격 PC에 준비된 MttVDD 여유 슬롯이 없습니다 · Virtual Driver Control에서 화면 수를 늘려 주세요',
    restartRequired: '원격 PC 재시작 후 MttVDD 드라이버를 사용할 수 있습니다',
    enumerationError: '원격 PC에서 모니터를 확인하지 못했습니다 · 원격 PC 설정 › 시스템·VDD에서 드라이버 상태를 확인하세요',
  };
  function vddReason() {
    if (S.info?.viewOnly) return t('보기 전용에서는 가상 모니터를 변경할 수 없습니다');
    if (S.display === 'desktopHeld') return t('원격 PC에서 보안(UAC) 화면을 처리하고 있습니다');
    if (S.privacyPaused) return t(PAUSED_HINT);
    if (S.reconnecting) return t('재연결 중');
    if (S.vddBusy) return t('처리 중…');
    const reason = S.info?.vddUnavailableReason;
    return t(Object.hasOwn(VDD_REASONS, reason) ? VDD_REASONS[reason] : '지금은 가상 모니터를 추가할 수 없습니다');
  }
  const vddLive = () => S.info && !S.ended && !S.reconnecting && !S.info.viewOnly && !S.vddBusy && S.display !== 'desktopHeld' && !S.privacyPaused;
  const canAddVdd = () => vddLive() && S.info.canAddVirtualDisplay === true;
  const canRemoveVdd = (id) => vddLive() && S.info.canRemoveVirtualDisplay && S.info.managedVirtualIds?.includes(id);
  function renderVddBtns() {
    const add = $('#b-vadd');
    add.hidden = !S.info || S.ended || S.display === 'waitingDisplay';
    if (S.pop !== 'vdd') return;
    if (add.hidden) setPop(null);
    else renderVdd();
  }
  function renderVdd() {
    const rows = [monitorHeader(t('원격 PC에 가상 모니터 추가'))];
    if (canAddVdd()) {
      for (const [id, w, hh] of PRESETS) {
        rows.push(monitorChoice(id, w + '×' + hh, id === '1080p' ? t('추천') : '', () => addVdd(w, hh)));
      }
    } else rows.push(h('p', { class: 'monitor-note', text: vddReason() }));
    const managed = mons().filter((m) => S.info.managedVirtualIds?.includes(m.id));
    if (managed.length) rows.push(monitorHeader(t('TailnetDesk 관리'), true));
    for (const m of managed) {
      rows.push(h('div', { class: 'pp-row' }, [
        h('span', { text: monLabel(m) + ' · ' + m.width + '×' + m.height }),
        h('button', { class: 'btn sm danger', type: 'button', text: t('제거'), disabled: !canRemoveVdd(m.id),
          data: { v: 'remove-' + m.id }, attrs: { 'aria-label': t('가상 모니터 #{id} 제거', { id: monNumber(m) }) }, on: { click: () => removeVdd(m.id) } }),
      ]));
    }
    updateChoices($('#vdd-pop'), rows);
  }
  async function changeVdd(operation, success, failure) {
    S.vddBusy = true; renderVddBtns(); drawCard();
    try {
      const ok = await operation();
      if (ok && S.pop === 'vdd') setPop(null);
      TD.toast(ok ? success : failure, ok ? 'ok' : 'err', { key: 'vdd' });
    } catch (e) { TD.toast(ipc.errText(e), 'err', { key: 'vdd' }); }
    finally {
      await refreshInfo(false);
      S.vddBusy = false;
      renderVddBtns(); drawCard();
    }
  }
  function addVdd(w, hh) {
    if (canAddVdd()) return changeVdd(() => ipc.addVirtualMonitor(sessionId, w, hh, 60),
      t('가상 모니터를 추가했습니다 · {w}×{h}', { w, h: hh }), t('가상 모니터를 추가하지 못했습니다'));
  }
  function removeVdd(mid) {
    if (canRemoveVdd(mid)) return changeVdd(async () => {
      await releaseAll();
      return ipc.removeVirtualMonitor(sessionId, mid);
    }, t('가상 모니터를 제거했습니다'), t('가상 모니터를 제거하지 못했습니다'));
  }
  function invalidateWindowRead() {
    ++winGen;
    if (refreshing) refreshPending = true;
  }
  function setMonitors(ids) {
    if (!S.info || S.ended || detaching) return Promise.resolve(false);
    const goal = ids.slice();
    pendingWinIds = goal;
    invalidateWindowRead();
    renderSeg();
    const task = monitorTail.then(() => applyMonitors(goal));
    monitorTail = task.catch(() => false);
    return task.finally(() => {
      if (pendingWinIds !== goal) return;
      pendingWinIds = null;
      renderSeg(); renderMoveButton();
      if (refreshPending) refreshWindowSet();
    });
  }
  async function applyMonitors(ids) {
    if (S.ended || S.reconnecting || ids.some(id => !monById(id))) return false;
    const before = S.winIds.slice();
    await releaseAll();
    if (S.ended || S.reconnecting) return false;
    try {
      const applied = await ipc.setWindowMonitors(sessionId, ids, before);
      if (S.ended || S.reconnecting) return false;
      const actual = Array.isArray(applied) && applied.length ? applied : ids;
      layoutPanes([...ids.filter(id => actual.includes(id)), ...actual]);
    } catch (e) {
      if (S.ended || S.reconnecting) return false;
      // 구버전 백엔드(set_window_monitors 없음): 단일 모니터 전환만 selectMonitor 로
      if (ids.length === 1 && /not found|unknown command/i.test(ipc.rawErr(e))) {
        if (!(await control({ kind: 'selectMonitor', monitorId: ids[0] }))) return false;
        if (S.ended || S.reconnecting) return false;
        layoutPanes(ids);
      } else { refreshPending = true; TD.toast(ipc.errText(e), 'err', { key: 'monitors' }); return false; }
    }
    S.openIds = Array.from(new Set(S.openIds.filter(id => !before.includes(id)).concat(S.winIds)));
    renderToolbar(); setTitle();
    rememberLayout();
    return true;
  }
  async function toggleMonitor(id, activate = false) {
    const ids = targetIds();
    if (elsewhere(id) || detaching) return;
    if (ids.includes(id)) {
      if (ids.length > 1) await setMonitors(ids.filter(x => x !== id));
    } else if (ids.length + S.openIds.filter(elsewhere).length >= 4) {
      replaceScreen(id);
    } else if (await setMonitors(splitOrder([...ids, id])) && activate && targetIds().includes(id)) {
      setActive(id);
    }
  }
  async function pickMonitor(id) {
    if (!S.info || S.ended || detaching) return;
    if (elsewhere(id)) {
      try { await ipc.openViewerWindow(sessionId, id); } catch (e) { TD.toast(ipc.errText(e), 'err'); }
      return;
    }
    if (isSplit()) return toggleMonitor(id, true);
    if (id === targetIds()[0]) return;
    if (S.openIds.length >= 4) return replaceScreen(id);
    await setMonitors([id]);
  }
  // Select an open split pane, add the destination, or switch the single view.
  function monitorKey(id) {
    if (isSplit() && inWin(id)) { setActive(id); focusCanvas(); return; }
    pickMonitor(id);
  }
  function cycleMonitor() {
    if (isSplit()) { const i = S.winIds.indexOf(S.activeMid); setActive(S.winIds[(i + 1) % S.winIds.length]); focusCanvas(); return; }
    const ms = mons().filter((m) => !elsewhere(m.id));
    if (ms.length < 2) return;
    const i = ms.findIndex((m) => m.id === S.activeMid);
    pickMonitor(ms[(i + 1) % ms.length].id);
  }
  function guardDisabled(btn, fn) { return () => { if (btn.getAttribute('aria-disabled') === 'true') { TD.toast(btn.dataset.tip, 'warn', { key: 'disabled' }); return; } fn(); }; }
  const { SPLIT_KEY } = TD.layout;
  const layouts = {
    2: [
      ['cols-2', '좌 / 우', '1:1', { x: 50 }],
      ['left-70', '좌 주력', '7:3', { x: 68 }],
      ['right-70', '우 주력', '3:7', { x: 32 }],
      ['rows-2', '상 / 하', '1:1', { y: 50 }],
    ],
    3: [
      ['hero-left-3', '좌 1 / 우 2단', '1 / (1/1)', { x: 60, y: 50 }],
      ['hero-right-3', '좌 2단 / 우 1', '(1/1) / 1', { x: 40, y: 50 }],
      ['hero-top-3', '상 1 / 하 2열', '1 / 2', { y: 60, x: 50 }],
      ['film-3', '아래 필름 띠', '3:1', { y: 75, x: 50 }],
      ['cols-3', '가로 3열', '1:1:1', { x1: 100 / 3, x2: 200 / 3 }],
      ['rows-3', '세로 3단', '1:1:1', { y1: 100 / 3, y2: 200 / 3 }],
      ['grid-2x2', '2×2 격자', '2 × 2', { x: 50, y: 50 }],
    ],
    4: [
      ['grid-2x2', '2×2 격자', '2 × 2', { x: 50, y: 50 }],
      ['hero-left-4', '좌 1 / 우 3단', '1 / (1/1/1)', { x: 60, y1: 100 / 3, y2: 200 / 3 }],
      ['hero-right-4', '좌 3단 / 우 1', '(1/1/1) / 1', { x: 40, y1: 100 / 3, y2: 200 / 3 }],
      ['film-4', '아래 필름 띠', '3:1', { y: 75, x1: 100 / 3, x2: 200 / 3 }],
      ['hero-top-4', '상 1 / 하 3열', '1 / 3', { y: 60, x1: 100 / 3, x2: 200 / 3 }],
      ['cols-4', '가로 4열', '1:1:1:1', { x1: 25, x2: 50, x3: 75 }],
      ['rows-4', '세로 4단', '1:1:1:1', { y1: 25, y2: 50, y3: 75 }],
    ],
  };
  let template = null, ratios = {}, drag = null;
  const axes = axis => Object.keys(template[3]).filter(k => k[0] === axis);
  function saveSplit() {
    if (!isSplit() || !template) return;
    const current = { template: template[0], ratios, ...TD.layout.snapshot(mons(), S.winIds) };
    const bySize = TD.peerSetting(SPLIT_KEY, S.info.peerId)?.bySize;
    TD.savePeerSetting(SPLIT_KEY, S.info.peerId, { ...current, bySize: { ...bySize, [S.winIds.length]: current } });
  }
  function savedSplit() {
    const saved = TD.peerSetting(SPLIT_KEY, S.info.peerId);
    const pref = saved?.bySize?.[S.winIds.length] || saved;
    if (!Array.isArray(pref?.ids) || !layouts[pref.ids.length] ||
        new Set(pref.ids).size !== pref.ids.length || !pref.ids.every(Number.isInteger)) return null;
    return pref;
  }
  function splitOrder(ids) {
    return TD.layout.order(S.info.peerId, mons()).filter(id => ids.includes(id));
  }
  // A boundary sits at the centre of the four-pixel track. Reserve the
  // adjoining half-tracks and leave equal space if the viewport is tiny.
  function trackBounds(axis, count, size) {
    const length = Math.max(1, size ?? (axis === 'x' ? panesEl.clientWidth : panesEl.clientHeight));
    const minPane = Math.min(140, Math.max(0, (length - 4 * count) / (count + 1)));
    return { edge: (minPane + 2) * 100 / length, gap: (minPane + 4) * 100 / length };
  }
  function clampBoundary(key, value, offsets = ratios, bounds = null) {
    const keys = axes(key[0]), i = keys.indexOf(key);
    const { edge, gap } = bounds || trackBounds(key[0], keys.length);
    const left = i ? offsets[keys[i - 1]] + gap : edge;
    const right = i < keys.length - 1 ? offsets[keys[i + 1]] - gap : 100 - edge;
    return Math.max(15, left, Math.min(85, right, value));
  }
  function paintRatios() {
    invalidateRects();
    if (!template) return;
    const dims = { x: panesEl.clientWidth, y: panesEl.clientHeight };
    for (const axis of ['x', 'y']) {
      const keys = axes(axis);
      if (!keys.length) continue;
      const bounds = trackBounds(axis, keys.length, dims[axis]);
      const { edge, gap } = bounds;
      // Project all boundaries into the available space after a resize.
      keys.forEach((k, i) => {
        ratios[k] = Math.min(100 - edge - gap * (keys.length - 1 - i), Math.max(edge + gap * i, ratios[k]));
      });
      for (const k of keys) {
        const v = ratios[k] = clampBoundary(k, ratios[k], ratios, bounds);
        if (Math.abs(template[3][k] - v) < 0.0001) panesEl.style.removeProperty('--split-' + k);
        else panesEl.style.setProperty('--split-' + k, v + '%');
        const handle = panesEl.querySelector('[data-axis="' + k + '"]');
        if (handle) {
          handle.setAttribute('aria-valuemin', String(Math.round(clampBoundary(k, 0, ratios, bounds))));
          handle.setAttribute('aria-valuemax', String(Math.round(clampBoundary(k, 100, ratios, bounds))));
          handle.setAttribute('aria-valuenow', String(Math.round(v)));
        }
      }
    }
    if (!panesEl.style.length) panesEl.removeAttribute('style');
  }
  function resetRatio(axis) {
    for (const key of axes(axis)) ratios[key] = template[3][key];
    paintRatios(); saveSplit();
  }
  function applyDrag() {
    if (!drag) return;
    drag.frame = 0;
    ratios[drag.key] = clampBoundary(drag.key, drag.value);
    paintRatios();
  }
  function finishDrag() {
    if (!drag) return;
    cancelAnimationFrame(drag.frame);
    applyDrag();
    const { el, pointer } = drag;
    drag = null;
    el.classList.remove('dragging');
    if (el.hasPointerCapture(pointer)) el.releasePointerCapture(pointer);
    saveSplit();
  }
  function makeSash(key, index) {
    const vertical = key[0] === 'x';
    const el = h('div', { class: 'split-sash', data: { axis: key }, attrs: {
      role: 'separator', tabindex: 0, 'aria-orientation': vertical ? 'vertical' : 'horizontal',
      'aria-label': t('분할선 {n}', { n: index + 1 }), 'aria-valuemin': 15, 'aria-valuemax': 85,
    } });
    el.addEventListener('pointerdown', e => {
      e.stopPropagation();
      if (paneDrag || drag || e.button !== 0 || !e.isPrimary) return;
      e.preventDefault();
      setPop(null);
      releaseAll();
      el.focus({ preventScroll: true });
      el.setPointerCapture(e.pointerId);
      el.classList.add('dragging');
      drag = { el, key, pointer: e.pointerId, value: ratios[key], frame: 0,
        origin: vertical ? e.clientX : e.clientY, start: ratios[key] };
    });
    function move(e) {
      if (drag?.el !== el || e.pointerId !== drag.pointer) return;
      e.stopPropagation();
      const delta = (vertical ? e.clientX : e.clientY) - drag.origin;
      drag.value = drag.start + delta * 100 / (vertical ? panesEl.clientWidth : panesEl.clientHeight);
      if (!drag.frame) drag.frame = requestAnimationFrame(applyDrag);
    }
    el.addEventListener('pointermove', move);
    for (const type of ['pointerup', 'pointercancel', 'lostpointercapture']) el.addEventListener(type, e => {
      if (drag?.el !== el || e.pointerId !== drag.pointer) return;
      if (type === 'pointerup') move(e);
      e.stopPropagation(); finishDrag();
    });
    el.addEventListener('dblclick', e => { e.stopPropagation(); resetRatio(key[0]); });
    el.addEventListener('keydown', e => {
      if (quick.command(e) === 'toolbar') return;
      e.stopPropagation();
      if (e.key === 'Home' || e.key === 'End') { e.preventDefault(); resetRatio(key[0]); return; }
      if (e.key === 'Escape') { finishDrag(); focusCanvas(); return; }
      const back = vertical ? 'ArrowLeft' : 'ArrowUp', next = vertical ? 'ArrowRight' : 'ArrowDown';
      if (e.key !== back && e.key !== next) return;
      e.preventDefault();
      ratios[key] = clampBoundary(key, ratios[key] + (e.key === back ? -5 : 5));
      paintRatios(); saveSplit();
    });
    return el;
  }
  window.addEventListener('blur', finishDrag);
  window.addEventListener('resize', paintRatios);
  function installLayout(choice, restore = null) {
    invalidateRects();
    orderRevision++;
    cancelPaneDrag();
    finishDrag();
    for (const el of panesEl.querySelectorAll('.split-sash')) el.remove();
    if (template) for (const k of Object.keys(template[3])) panesEl.style.removeProperty('--split-' + k);
    panesEl.removeAttribute('style');
    delete panesEl.dataset.layout;
    template = null;
    if (!isSplit()) return;
    const saved = savedSplit(), list = layouts[S.winIds.length];
    template = choice || list.find(x => x[0] === saved?.template) || list[0];
    panesEl.dataset.layout = template[0];
    ratios = { ...template[3], ...restore };
    for (const [index, k] of Object.keys(ratios).entries()) {
      const v = saved?.ratios?.[k];
      if (!choice && template[0] === saved?.template && Number.isFinite(v)) ratios[k] = v;
      panesEl.append(makeSash(k, index));
    }
    paintRatios(); saveSplit();
  }
  function closeSplitEditor() {
    setPop(null);
    TD.tooltip.hide();
    focusCanvas();
  }
  function renderSplit() {
    if (S.pop !== 'split') return;
    const box = $('#split-pop');
    const choices = (layouts[S.winIds.length] || []).map(option => {
      const [id, label, hint] = option;
      const preview = h('span', { class: 'split-mini', data: { layout: id, count: S.winIds.length }, attrs: { 'aria-hidden': 'true' } },
        S.winIds.map(() => h('span')));
      const title = t(label);
      return h('button', { class: 'split-choice', type: 'button', data: { v: id },
        attrs: { 'aria-pressed': String(template === option), 'aria-label': title + ' · ' + hint },
        on: { click: () => { installLayout(option); renderSplit(); } } },
      [preview, h('span', { text: title }), h('small', { text: hint })]);
    });
    const slots = mons().map(m => {
      const ids = targetIds(), on = ids.includes(m.id), away = elsewhere(m.id);
      const name = monName(m) + (away ? ' · ' + t('다른 창에 열림') : '');
      return h('button', { class: 'split-slot', type: 'button', data: { v: 'monitor-' + m.id },
        disabled: detaching || away || (on && ids.length === 1),
        attrs: { 'aria-pressed': String(on), 'aria-label': name, 'data-tip': name },
        on: { click: () => toggleMonitor(m.id) } },
      [TD.icon(away ? 'popout' : on ? 'check' : 'plus'), monLabel(m)]);
    });
    const rotate = h('button', { class: 'btn ghost sm', type: 'button', data: { v: 'rotate' },
      disabled: !isSplit() || !!pendingWinIds || detaching, on: { click: () => {
        const ids = S.winIds.slice(1).concat(S.winIds[0]);
        reorder(ids, S.activeMid);
      } } }, [TD.icon('sync'), t('순서 순환')]);
    const resetLayout = h('button', { class: 'btn ghost sm', type: 'button', data: { v: 'layout-reset' }, text: t('배치 초기화'),
      disabled: !isSplit() || !!pendingWinIds || detaching,
      on: { click: () => {
        if (pendingWinIds || detaching || S.ended || S.reconnecting) return;
        TD.layout.reset(S.info.peerId, mons());
        orderRevision++;
        layoutPanes(splitOrder(S.winIds)); rememberLayout(); renderSeg(); setTitle();
      } } });
    const resetSize = h('button', { class: 'btn ghost sm', type: 'button', data: { v: 'reset' }, text: t('비율 초기화'),
      on: { click: () => { installLayout(template); renderSplit(); } } });
    const end = h('button', { class: 'btn ghost sm', type: 'button', data: { v: 'end' },
      attrs: { 'data-tip': t('스플릿 끝내기 · 이 패널만 보기') }, disabled: !!pendingWinIds || detaching,
      on: { click: async () => { if (await setMonitors([S.activeMid]) && S.pop === 'split') closeSplitEditor(); } } },
    [TD.icon('window-close', true), t('스플릿 종료')]);
    const done = h('button', { class: 'btn sm', type: 'button', data: { v: 'done' },
      attrs: { 'aria-keyshortcuts': 'Enter' }, on: { click: closeSplitEditor } },
    [t('완료'), h('kbd', { text: 'Enter', attrs: { 'aria-hidden': 'true' } })]);
    updateChoices(box, [
      h('div', { class: 'split-heading' }, [h('strong', { text: t('배치 변경') }),
        ...(isSplit() ? [resetSize] : []), TD.ib('close', t('닫기'), closeSplitEditor)]),
      h('div', { class: 'split-options' }, choices),
      h('div', { class: 'split-line' }, [h('span', { text: t('스플릿에 넣을 모니터') }), h('div', { class: 'split-slots' }, slots)]),
      h('div', { class: 'split-line split-order' }, [
        h('span', { text: t('칸 순서') + ' · ' + S.winIds.map(id => monLabel(monById(id))).join(' → ') }),
        h('div', { class: 'split-actions' }, isSplit() ? [resetLayout, rotate] : [rotate]),
      ]),
      h('div', { class: 'split-footer' }, isSplit() ? [end, done] : [done]),
    ]);
  }
  $('#b-split').addEventListener('click', guardDisabled($('#b-split'), async () => {
    if (S.pop === 'split') { setPop(null); return; }
    if (!isSplit()) {
      const ids = [S.activeMid, ...splitOrder(freeMonitors().map(m => m.id))].filter(id => monById(id)).slice(0, 4 - S.openIds.filter(elsewhere).length);
      if (ids.length > 1 && !await setMonitors(splitOrder(ids))) return;
    }
    setPop('split');
  }));
  const freeMonitors = () => mons().filter((m) => !inWin(m.id) && !S.openIds.includes(m.id));
  function monitorHeader(label, section = false) {
    return h('div', { class: section ? 'pp-h monitor-section' : 'pp-h' }, [h('strong', { text: label })]);
  }
  function monitorChoice(id, label, detail, click) {
    return h('button', { type: 'button', class: 'btn ghost monitor-choice', data: { v: id }, on: { click } },
      [h('span', { text: label }), h('span', { text: detail })]);
  }
  function updateChoices(box, rows) {
    const focused = box.contains(document.activeElement) ? document.activeElement.dataset.v : null;
    box.replaceChildren(...rows);
    if (focused) {
      const next = Array.from(box.querySelectorAll('button:enabled')).find((b) => b.dataset.v === focused);
      (next || popButton(S.pop)).focus({ preventScroll: true });
    }
  }
  function renderPopout() {
    const free = freeMonitors();
    const rows = [];
    function group(label, monitors, action, run) {
      if (!monitors.length) return;
      rows.push(monitorHeader(t(label), rows.length > 0));
      for (const m of monitors) rows.push(monitorChoice(m.id,
        monName(m) + ' · ' + m.width + '×' + m.height, t(action), () => run(m.id)));
    }
    const space = Math.max(0, 4 - S.openIds.length);
    if (isSplit() || (space && free.length)) group('현재 창', S.winIds.map(monById).filter(Boolean), '새 창으로 분리', detachMonitor);
    group('열리지 않은 모니터', free, space ? '새 창으로 분리' : '화면 교체', mid => space ? openSeparate([mid]) : replaceScreen(mid));
    group('다른 창에 열림', mons().filter(m => elsewhere(m.id)), '창으로 이동', async mid => {
      setPop(null);
      try { await ipc.openViewerWindow(sessionId, mid); }
      catch (e) { TD.toast(ipc.errText(e), 'err'); }
    });
    const detached = mons().filter(m => elsewhere(m.id));
    if (detached.length) {
      rows.push(monitorHeader(t('다시 합치기'), true));
      for (const m of detached) rows.push(monitorChoice('join-' + m.id, monName(m), t('이 창으로 가져오기'), () => joinMonitor(m.id, S.activeMid)));
    }
    if (free.length > 1 && free.length <= space) rows.push(h('div', { class: 'monitor-section' }, [
      h('button', { type: 'button', class: 'btn', data: { v: 'all' }, text: t('남은 모니터 모두 따로 열기'),
        on: { click: () => openSeparate(free.map(m => m.id)) } }),
    ]));
    updateChoices($('#popout-pop'), rows);
  }
  function chooseScreen(title, choices, run) {
    if (TD.dialogOpen() || !choices.length) return;
    setPop(null);
    releaseAll();
    const version = moveVersion();
    const body = h('div', { class: 'dlg-b monitor-choices' }, choices.map(m =>
      monitorChoice(m.id, monName(m), m.width + '×' + m.height, () => {
        dialog.close();
          if (version === moveVersion() && !S.ended && !S.reconnecting && S.openIds.includes(m.id)) run(m.id);
      })));
    const dialog = TD.dialog({ title, body, size: 'sm' });
  }
  function replaceScreen(mid) {
    chooseScreen(t('교체할 화면을 선택하세요'), mons().filter(m => S.openIds.includes(m.id)), source =>
      transferScreen({ kind: 'replace', source, replacement: mid }));
  }
  function joinMonitor(source, anchor) {
    return transferScreen({ kind: 'join', source, anchor });
  }
  async function transferScreen(transfer) {
    if (pendingWinIds || detaching || S.ended || S.reconnecting) return;
    setPop(null);
    detaching = true;
    invalidateWindowRead();
    renderSeg();
    try {
      await releaseAll();
      const open = await ipc.invoke('set_window_monitors', { sessionId, monitorIds: S.winIds, transfer });
      if (S.ended) return;
      if (Array.isArray(open)) S.openIds = open;
      if (transfer.kind === 'separate') {
        layoutPanes([transfer.replacement]);
        rememberLayout();
        } else if (transfer.kind === 'replace') {
          TD.layout.replace(S.info.peerId, mons(), transfer.source, transfer.replacement);
          if (inWin(transfer.source)) {
            const ids = S.winIds.map(id => id === transfer.source ? transfer.replacement : id);
            if (S.activeMid === transfer.source) S.activeMid = transfer.replacement;
            layoutPanes(ids);
          }
        rememberLayout();
      }
    } catch (e) { TD.toast(ipc.errText(e), 'err', { key: 'monitors' }); }
    finally {
      detaching = false;
      renderToolbar(); setTitle();
      await refreshWindowSet();
    }
  }
  async function detachMonitor(mid) {
    if (pendingWinIds || detaching || !inWin(mid) || S.ended || S.reconnecting) return;
    if (!isSplit()) {
      const replacement = splitOrder(freeMonitors().map(m => m.id))[0];
      if (replacement != null && S.openIds.length < 4) return transferScreen({ kind: 'separate', source: mid, replacement });
      return;
    }
    setPop(null);
    detaching = true;
    invalidateWindowRead();
    renderSeg();
    try {
      await releaseAll();
      // The backend moves the caller's tile and rolls back if window creation fails.
      await ipc.openViewerWindow(sessionId, mid);
      if (S.ended) return;
      if (inWin(mid)) layoutPanes(S.winIds.filter(id => id !== mid));
      if (!S.openIds.includes(mid)) S.openIds.push(mid);
      rememberLayout(); setTitle();
      refreshPending = true;
    } catch (e) { TD.toast(t('새 창을 열 수 없습니다') + ' · ' + ipc.errText(e), 'err'); }
    finally {
      detaching = false;
      renderToolbar();
      if (refreshPending) refreshWindowSet();
    }
  }
  async function openSeparate(ids) {
    setPop(null);
    for (const mid of ids) {
      if (S.ended || S.reconnecting || !monById(mid) || inWin(mid) || elsewhere(mid)) continue;
      try {
        await ipc.openViewerWindow(sessionId, mid);
        if (!S.openIds.includes(mid)) S.openIds.push(mid);
        rememberLayout();
        renderSeg();
      } catch (e) { TD.toast(t('새 창을 열 수 없습니다') + ' · ' + ipc.errText(e), 'err'); return false; }
    }
    return true;
  }
  function popOut() {
    if (pendingWinIds || detaching) return;
    const bp = $('#b-pop');
    if (bp.getAttribute('aria-disabled') === 'true') { TD.toast(bp.dataset.tip, 'warn', { key: 'disabled' }); return; }
    togglePop('popout')();
  }
  $('#b-pop').addEventListener('click', popOut);

  /* ---------- 툴바 상태 ---------- */
  const desktopLabel = (d) => ({ default: t('사용자 데스크톱'), winlogon: t('잠금 화면'), screenSaver: t('화면 보호기') }[d] || '');
  function setDisabled(btn, off, reason, normalTip) {
    if (off) { btn.setAttribute('aria-disabled', 'true'); btn.dataset.tip = reason; }
    else { btn.removeAttribute('aria-disabled'); btn.dataset.tip = normalTip; }
  }
  const PAUSED_HINT = '호스트가 화면 공유를 일시 중지한 동안에는 사용할 수 없습니다';
  const canTransfer = () => S.display === 'ready' && !S.privacyPaused && S.info?.activeDesktop === 'default';
  const transferHint = (fallback) => t(S.privacyPaused ? PAUSED_HINT : S.display === 'ready' && !canTransfer()
    ? '보안 화면에서는 파일과 클립보드 전송이 일시 중지됩니다' : fallback);
  function syncChipTip() {
    const i = S.info;
    if (!i) return;
    const m = monById(S.activeMid);
    const nm = peerTitle() !== TD.safeDisplay(i.peerName) ? peerTitle() + ' (' + TD.safeDisplay(i.peerName) + ')' : TD.safeDisplay(i.peerName);
    const monInfo = m ? TD.safeDisplay(m.name) + ' ' + m.width + '×' + m.height : '';
    $('#chip').dataset.tip = TD.safeDisplay(`${nm} · ${i.peerIp}\n${monInfo}${desktopLabel(i.activeDesktop) ? ' · ' + desktopLabel(i.activeDesktop) : ''}`);
  }
  function renderToolbar() {
    const i = S.info; if (!i) return;
    picker.check();
    renderMoveButton();
    const caps = Array.isArray(i.capabilities) ? i.capabilities : [];
    const sas = caps.includes('desktopState') || caps.includes('sendSas');
    setDisabled($('#b-sas'), i.viewOnly || !sas, !sas ? t('Ctrl+Alt+Del · 이 PC 미지원') : t('Ctrl+Alt+Del · 보기 전용'), 'Ctrl+Alt+Del');
    const held = !canTransfer();
    fileManager.refresh();
    syncClipBtn();
    if (held && S.pop === 'clip') setPop(null);
    syncSnapBtn();
    const mode = $('#b-mode');
    mode.setAttribute('aria-pressed', String(i.viewOnly));
    mode.dataset.tip = i.viewOnly ? t('보기 전용 켜짐') : t('보기 전용');
    const sc = $('#b-scale');
    sc.setAttribute('aria-pressed', String(S.scale === 'actual'));
    TD.setIcon(sc, S.scale === 'actual' ? 'scale-actual' : 'scale-fit');
    sc.dataset.tip = S.scale === 'actual' ? t('원본 1:1') : t('창에 맞춤');
    syncChipTip();
    renderSeg();
    renderPop();
    renderShield();
    if (S.pop === 'clip') renderClip();
  }
  /* #10 FPS: 최근 64프레임 링 버퍼 → 지난 1초 프레임 수(목표 FPS 상한) · 1.2초 넘게 새 프레임이 없으면 "대기" */
  function fpsNow() {
    const now = performance.now();
    let n = 0;
    for (let k = 0; k < FT_N; k++) if (S.ft[k] && now - S.ft[k] <= 1000) n++;
    const cap = (S.info && S.info.targetFps) || 60;
    return Math.min(n, cap);
  }
  const chipName = $('#c-name'), chipDot = $('#c-dot'), chipMs = $('#c-ms'), fpsEl = $('#c-fps');
  function setText(el, value) { const safe = TD.safeDisplay(value); if (el.textContent !== safe) el.textContent = safe; }
  function renderChip() {
    if (!OV.open && $('#perf-panel').hidden) return;
    const i = S.info;
    if (OV.open) {
      setText(chipName, i ? peerTitle() : t('연결 중'));
      const kind = S.path || 'unknown';
      const dot = 'dot ' + (S.ended ? 'err' : S.reconnecting ? 'warn' : kind === 'direct' ? 'ok' : kind === 'derp' ? 'vio' : '');
      if (chipDot.className !== dot) chipDot.className = dot;
    }
    setText(chipMs, S.ended ? t('종료') : S.reconnecting ? t('재연결 중') : S.latency != null ? S.latency + 'ms' : '—');
    const idle = !S.ended && !S.reconnecting && !S.privacyPaused && S.gotFrame && performance.now() - S.lastFrameAt > IDLE_MS;
    const uac = i?.activeDesktop === 'winlogon' && canInput();
    fpsEl.classList.toggle('uac', uac);
    fpsEl.classList.toggle('idle', idle && !uac);
    setText(fpsEl, S.ended || S.reconnecting ? '' : S.privacyPaused ? t('일시 중지') : S.display === 'desktopHeld' ? t('보안 화면') : S.display === 'waitingDisplay' ? t('화면 없음') : i && i.activeDesktop === 'winlogon' ? (uac ? t('UAC 제어') : t('잠금')) : idle ? t('대기') : fpsNow() + 'fps');
    const tip = uac ? t('UAC 보안 화면 제어') : t('화면 변화가 있을 때만 프레임을 전송합니다 · 대기는 정상입니다');
    if (fpsEl.dataset.tip !== tip) fpsEl.dataset.tip = tip;
  }
  function setTitle() {
    if (!S.info) return;
    const m = monById(S.activeMid);
    const where = isSplit() ? ' · ' + t('모니터 {n}', { n: S.winIds.map((id) => monLabel(monById(id))).join('+') }) : m && mons().length > 1 ? ' · ' + monName(m) : '';
    ipc.win.setTitle(TD.safeDisplay(`${peerTitle()}${where} — TailnetDesk`));
  }

  /* ---------- 세션 제어 ---------- */
  async function control(command, okMsg) {
    try { await ipc.sendSessionControl(sessionId, command); if (okMsg) TD.toast(okMsg, 'info', { key: 'ctl:' + command.kind }); return true; }
    catch (e) { TD.toast(ipc.errText(e), 'err', { key: 'ctl:' + command.kind }); return false; }
  }
  async function setQuality(q) {
    const opt = QUALITY.find((x) => x.value === q);
    if (await control({ kind: 'setQuality', profile: q, targetFps: opt.fps }, t('화질') + ' · ' + t(opt.tip))) { S.info.quality = q; S.info.targetFps = opt.fps; renderToolbar(); }
  }
  function syncActualSize(p) {
    if (!p) return;
    if (S.scale !== 'actual' || !p.canvas.width || !p.canvas.height) {
      p.canvas.style.removeProperty('--rc-w');
      p.canvas.style.removeProperty('--rc-h');
      if (!p.canvas.style.length) p.canvas.removeAttribute('style');
      return;
    }
    const dpr = window.devicePixelRatio > 0 ? window.devicePixelRatio : 1;
    p.canvas.style.setProperty('--rc-w', (p.canvas.width / dpr) + 'px');
    p.canvas.style.setProperty('--rc-h', (p.canvas.height / dpr) + 'px');
  }
  function syncAllActualSizes() {
    for (const p of panes.values()) syncActualSize(p);
  }
  let dprQuery = null;
  function onDprChange() {
    watchDpr();
    if (S.scale === 'actual') { syncAllActualSizes(); invalidateRects(); }
  }
  function watchDpr() {
    if (dprQuery) dprQuery.removeEventListener('change', onDprChange);
    const dpr = window.devicePixelRatio > 0 ? window.devicePixelRatio : 1;
    dprQuery = window.matchMedia ? window.matchMedia(`(resolution: ${dpr}dppx)`) : null;
    if (dprQuery) dprQuery.addEventListener('change', onDprChange);
  }
  watchDpr();
  window.addEventListener('resize', () => { if (S.scale === 'actual') { syncAllActualSizes(); invalidateRects(); } });
  function setScale(v) {
    S.scale = v;
    syncAllActualSizes();
    invalidateRects();
    stage.classList.toggle('fit', v === 'fit');
    stage.classList.toggle('actual', v === 'actual');
    renderToolbar();
  }
  $('#b-scale').addEventListener('click', () => setScale(S.scale === 'fit' ? 'actual' : 'fit'));
  $('#b-sas').addEventListener('click', guardDisabled($('#b-sas'), () => control({ kind: 'sendSas' }, t('Ctrl+Alt+Del 전송'))));
  $('#b-key').addEventListener('click', () => control({ kind: 'requestKeyframe' }, t('화면을 다시 받습니다')));
  let modeBusy = false;
  $('#b-mode').addEventListener('click', async () => {
    if (!S.info || S.ended || modeBusy) return;
    const next = !S.info.viewOnly;
    modeBusy = true;
    const btn = $('#b-mode');
    btn.setAttribute('aria-busy', 'true');
    try {
      if (next) await releaseAll();
      if (!S.info || S.ended) return;
      if (await control({ kind: 'setViewOnly', viewOnly: next }, next ? t('보기 전용') : t('조작 모드'))) {
        if (S.info && !S.ended) { S.info.viewOnly = next; applyMode(); renderToolbar(); }
      }
    } finally {
      modeBusy = false;
      btn.removeAttribute('aria-busy');
    }
  });
  $('#b-full').addEventListener('click', async () => {
    const on = !(await ipc.win.isFullscreen());
    await ipc.win.setFullscreen(on);
    syncFullscreen(on);
  });
  function syncFullscreen(on = S.fullscreen) {
    S.fullscreen = !!on;
    const b = $('#b-full');
    const label = t(S.fullscreen ? '전체화면 끝내기' : '전체화면');
    b.setAttribute('aria-pressed', String(S.fullscreen));
    TD.setIcon(b, S.fullscreen ? 'fullscreen-exit' : 'fullscreen');
    b.setAttribute('aria-label', label);
    b.dataset.tip = label;
  }
  document.addEventListener('fullscreenchange', () => syncFullscreen(!!document.fullscreenElement));
  $('#b-disc').addEventListener('click', disconnect);
  function applyMode() { stage.classList.toggle('view-only', !!(S.info && S.info.viewOnly)); }

  async function disconnect() {
    if (S.ended) { closeWindow(); return; }
    await releaseAll();
    try { await ipc.disconnectSession(sessionId); } catch (e) { /* 이미 끊김 */ }
    ended(() => ({ title: t('연결을 끊었습니다'), actions: [closeBtn] }));
    closeWindow();
  }
  async function closeWindow() {
    try { await ipc.closeViewerWindow(sessionId, S.activeMid); } catch (e) { /* 폴백 */ }
    ipc.win.close();
  }
  /* connect_peer 는 런처 전용 → 런처에 요청을 넘기고(localStorage) 이 창은 닫음 */
  function reconnect() {
    if (!S.info) { closeWindow(); return; }
    try { localStorage.setItem(RECONNECT_KEY, JSON.stringify({ peerId: S.info.peerId, sessionId, viewOnly: !!S.info.viewOnly, at: Date.now() })); } catch (e) { /* 무시 */ }
    stats.reconnectRequested = true;
    closeWindow();
  }
  function ended(spec) {
    if (S.ended) return;
    S.ended = true;
    stopTimers();
    cancelPaneDrag();
    S.reconnecting = false;
    invalidateInput();
    for (const p of panes.values()) if (p.h264) { p.h264.close(); p.h264 = null; }
    S.keyAsked.clear();
    setPop(null);
    hideConfirm();
    clearTimeout(curtainNote); curtainNote = 0;
    S.curtain.active = false; S.curtain.busy = false;
    renderToolbar();
    renderChip();
    card(spec);
  }
  const lostSpec = () => ({ title: t('원격 연결이 끊어졌습니다'), sub: t('네트워크가 돌아오지 않았거나 상대 PC가 연결을 끝냈습니다'), dim: true, actions: [againBtn, closeBtn] });

  /* ---------- #9 재연결 유예 ---------- */
  function onSessionState(next) {
    if (next.state === 'reconnecting') {
      const first = !S.reconnecting;
      S.reconnecting = true;
      if (first) {
        recoverySelection = TD.layout.snapshot(mons(), [S.activeMid]);
        invalidateInput(); invalidateWindowRead(); setPop(null); cancelPaneDrag();
        dropShieldsForReconnect();
        S.frameGen++;
        S.gotFrame = false;
        for (const p of panes.values()) clearPane(p);
        stage.classList.add('waiting');
        renderToolbar();
      }
      const n = next.reconnectAttempt || 1, max = next.reconnectMax || 5;
      card(() => ({ title: t('연결이 잠시 끊어졌습니다'), sub: t('재연결 중 ({n}/{max})…', { n, max }), spin: true, dim: true, cls: 'reconnect', actions: [discBtn] }));
      renderChip();
    } else if (next.state === 'connected') {
      if (!S.reconnecting) return;
      S.reconnecting = false;
      refreshWindowSet();
      renderToolbar(); fileManager.sync();
      quick.reload();
      // Clear any already delivered presses before accepting input on the recovered connection.
      releaseAll();
      if (S.display !== 'ready' || S.privacyPaused) applyDisplay(); else if (S.gotFrame) card(null); else waitCard();
      requestKey(true);
      renderChip();
      TD.toast(t('연결이 복구되었습니다'), 'ok', { key: 'recovered' });
    } else {
      ended(lostSpec);
    }
  }

  const canInput = () => S.info && !S.info.viewOnly && !S.ended && !S.reconnecting && !awaitingSnapshot && !recoverySelection && S.controllable &&
    !S.uipi && S.gotFrame && S.display === 'ready' && !S.privacyPaused && !pendingWinIds && !detaching;
  function actionBlock() {
    if (S.info?.viewOnly) return '보기 전용';
    if (S.info?.activeDesktop !== 'default' || !canInput() || !activePane()?.gotFrame) return '지금은 빠른 액션을 실행할 수 없습니다';
    return S.info.capabilities?.includes('quickActionChord') ? '' : '이 PC는 빠른 액션을 지원하지 않습니다';
  }
  function moveBlock(id = S.activeMid) {
    if (S.info?.viewOnly) return t('보기 전용');
    if (mons().length < 2) return t('옮길 다른 모니터가 없습니다');
    if (!S.info?.capabilities?.includes('moveWindow')) return t('상대 PC가 창 옮기기를 지원하지 않습니다. TailnetDesk를 업데이트한 뒤 다시 연결하세요');
    if (S.info.activeDesktop !== 'default' || !canInput() || !panes.get(id)?.gotFrame) return t('지금은 창을 옮길 권한이 없습니다');
    if (S.buttons.size || paneDrag || drag || toolbarTools.dragging() || detaching || pendingWinIds) return t('진행 중인 조작을 먼저 마치세요');
    return '';
  }
  const moveVersion = () => JSON.stringify([S.frameGen, S.epoch, S.info?.peerId, mons(), S.info?.viewOnly, S.reconnecting, S.ended]);
  const picker = TD.windowMove.create({
    screens: mons, label: monName, rect: id => panes.get(id)?.el.getBoundingClientRect(), block: moveBlock, version: moveVersion,
    focus: focusCanvas, show: monitorKey, swallow: e => K.swallow.add(resolveCode(e)),
    beforeOpen() {
      setPop(null);
      TD.monitorMenu.close(false);
      TD.tooltip.hide();
      dropHeld();
      clearTimeout(S.move.timer);
      S.move.timer = null; S.move.queued = null;
      for (const key of S.pressed) { K.swallow.add(key); sendKey(key, false); }
      S.pressed.clear();
    },
    request(operation) {
      const generation = moveVersion();
      return queueInput(() => generation === moveVersion() &&
        (operation.kind !== 'inspect' || picker.active()) && ipc.invoke('window_move', { sessionId, operation }));
    },
  });
  function showWindowMove(id = S.activeMid) { return picker.open(id); }
  function renderMoveButton(shortcut = quick.moveShortcut?.()) {
    quick.sync();
    const reason = moveBlock();
    const tip = t('창 옮기기') + (shortcut ? ' · ' + shortcut : '');
    setDisabled($('#b-move'), !!reason, reason, tip);
    $('#b-move').setAttribute('aria-label', tip);
    ariaShortcut($('#b-move'), shortcut);
  }
  function ariaShortcut(el, display) {
    if (display) el.setAttribute('aria-keyshortcuts', display.replace(/\bCtrl\b/, 'Control').replace(/\bWin\b/, 'Meta'));
    else el.removeAttribute('aria-keyshortcuts');
  }
  function updateMonitorLabel(seg, split) {
    const key = quick.viewerKey('cycle');
    seg.setAttribute('aria-label', split ? t('스플릿에 넣을 모니터') : t('모니터 순환') + (key ? ' (' + key + ')' : ''));
    ariaShortcut(seg, key);
  }
  $('#b-move').addEventListener('click', () => showWindowMove());
  const toolbarTools = TD.viewerTools.create({
    toggle: toggleToolbar, open: () => OV.open, reveal: ovEnter, closePop: () => setPop(null), focus: focusCanvas,
    canDrag: () => !S.buttons.size && !paneDrag && !drag && !picker.active() && !TD.monitorMenu.active() && !TD.dialogOpen(),
    prepare() {
      clearTimeout(OV.t); OV.t = null; OV.leaveAt = 0;
      TD.tooltip.hide(); dropHeld();
      if (S.pressed.size) releaseAll();
    },
  });
  const quick = TD.quick.create({
    clickOnly: () => S.clickOnly, retractMs: RETRACT_MS, sharedSettings: sharedRailSettings,
    peerName: peerTitle, moveBlock: () => moveBlock(), moveWindow: () => showWindowMove(),
    canReveal: () => !S.buttons.size && !paneDrag && !drag && !picker.active() && !TD.monitorMenu.active() && !toolbarTools.dragging() && !TD.dialogOpen(),
    onMoveShortcut(display) {
      renderMoveButton(display || '');
      updateMonitorLabel($('#mseg'), isSplit());
      syncSnapBtn();
      toolbarTools.shortcut(quick.viewerKey('toolbar'));
      ariaShortcut($('#b-actions'), quick.viewerKey('dock'));
      if (S.pop === 'help') renderHelp();
    },
    blocked: actionBlock, focusCanvas, closeTop: () => setPop(null),
    run(id, current) {
      // The host requires a clean key state. Preserve physically held Shift around the chord.
      const shifts = [...S.pressed].filter(isShift);
      if (S.pressed.size !== shifts.length || S.buttons.size) return false;
      for (const key of shifts) sendKey(key, false);
      const result = queueInput(() => current() && !actionBlock() && ipc.runQuickAction(sessionId, id));
      for (const key of shifts) sendKey(key, true);
      return result;
    },
  });
  const shortcutEditor = TD.shortcuts.create({
    host: hpop, quick,
    close() { setPop(null); $('#b-custom').focus({ preventScroll: true }); },
  });
  /* ---------- §11.3 원격 화면 상태: ready · waitingDisplay(모니터 0) · desktopHeld(UAC 보안 화면) ---------- */
  const DISPLAY = new Set(['ready', 'waitingDisplay', 'desktopHeld']);
  const PRESETS = [['1080p', 1920, 1080], ['1440p', 2560, 1440], ['4K', 3840, 2160]];
  function clearPane(p) {
    // 보안 화면 · 모니터 없음: 마지막 픽셀을 남기지 않음
    p.ctx.fillStyle = '#000';
    p.ctx.fillRect(0, 0, p.canvas.width, p.canvas.height);
    if (p.h264) { p.h264.close(); p.h264 = null; }
    p.gotFrame = false;
    p.el.classList.add('waiting');
  }
  const heldSpec = () => ({
    title: t('연결 유지 중'), sub: t('원격 PC에서 보안(UAC) 화면을 처리하고 있습니다'),
    hint: t('처리가 끝나면 화면이 자동으로 돌아옵니다 · 그동안 입력 · 클립보드 · 파일 전송은 멈춥니다'),
    cls: 'full hold', actions: [discBtn],
  });
  const recheckBtn = () => h('button', { class: 'btn', type: 'button', id: 'nd-recheck', text: t('다시 확인'), on: { click: () => refreshInfo(true) } });
  const presetRow = () => {
    const g = TD.seg(t('가상 모니터 해상도'), PRESETS.map(([v, w, hh]) => ({ value: v, label: v, tip: w + '×' + hh + ' · 60Hz' })), S.vddPreset, (v) => {
      S.vddPreset = v; drawCard();
      const b = document.querySelector('#card .nd-presets [aria-pressed="true"]'); if (b) b.focus();
    });
    g.classList.add('nd-presets');
    return g;
  };
  const addVddCardBtn = () => h('button', {
    class: 'btn dlg primary', type: 'button', id: 'nd-add', disabled: S.vddBusy,
    attrs: { 'aria-busy': S.vddBusy ? 'true' : null }, text: S.vddBusy ? t('추가 중…') : t('가상 모니터 추가'),
    on: { click: () => { const pr = PRESETS.find((x) => x[0] === S.vddPreset) || PRESETS[0]; addVdd(pr[1], pr[2]); } },
  });
  const noDisplaySpec = () => {
    const can = canAddVdd() || (S.vddBusy && S.info?.canAddVirtualDisplay);
    return {
      title: t('원격 PC에 연결된 모니터가 없습니다'),
      sub: can ? t('가상 모니터를 추가하면 바로 화면이 나타납니다') : t('원격 PC에 모니터를 연결하거나 가상 모니터를 켜 주세요'),
      hint: can ? '' : vddReason(),
      cls: 'full nodisp',
      actions: (can ? [presetRow, () => h('span', { class: 'vc-break', attrs: { 'aria-hidden': 'true' } }), addVddCardBtn] : []).concat([recheckBtn, discBtn]),
    };
  };
  /* v1.1 호스트가 화면 공유를 멈춤 — 연결은 살아 있고, 호스트가 다시 시작하면 카드가 스스로 사라짐 */
  const privacyDiscBtn = () => h('button', { class: 'btn dlg danger', type: 'button', id: 'privacy-disc', text: t('연결 끊기'), on: { click: () => disconnect() } });
  const privacySpec = () => ({
    title: t('호스트가 화면 공유를 일시 중지했습니다'),
    sub: t('연결은 유지되고 있습니다 · 호스트가 다시 시작하면 화면이 자동으로 돌아옵니다'),
    hint: t('그동안 화면 · 입력 · 클립보드 · 파일 전송은 모두 멈춥니다'),
    cls: 'full privacy', actions: [privacyDiscBtn],
  });
  function applyDisplay() {
    stage.classList.toggle('held', S.display !== 'ready' || S.privacyPaused);
    if (S.ended || S.reconnecting) return;
    if (S.privacyPaused) card(privacySpec);
    else if (S.display === 'desktopHeld') card(heldSpec);
    else if (S.display === 'waitingDisplay') card(noDisplaySpec);
    else if (S.cardSpec === heldSpec || S.cardSpec === noDisplaySpec || S.cardSpec === privacySpec) { if (S.gotFrame) card(null); else waitCard(); }
  }
  /* desktop-state · session-state 공용 — epoch 가 오래된 이벤트는 무시 */
  function setDisplay(ds, o) {
    const x = o || {};
    if (Number.isFinite(x.epoch)) { if (x.epoch < S.epoch) return; S.epoch = x.epoch; }
    if (typeof x.uipi === 'boolean') {
      const was = S.uipi;
      S.uipi = x.uipi;
      if (S.uipi && !was && !S.ended) TD.toast(t('현재 창은 관리자 권한 앱이라 호스트에서 직접 조작해야 합니다'), 'warn', { key: 'uipi', ms: 8000 });
    }
    const next = DISPLAY.has(ds) ? ds : 'ready';
    const desktop = S.info?.activeDesktop;
    const boundary = next !== S.display || (S.desktop !== null && desktop !== S.desktop);
    const wasControllable = S.controllable;
    if (typeof x.controllable === 'boolean') S.controllable = x.controllable;
    else if (boundary || S.info?.viewOnly) S.controllable = true;
    S.desktop = desktop;
    if (!boundary) {
      picker.check();
      renderMoveButton();
      if (wasControllable && !S.controllable) releaseAll();
      if (next !== 'ready') applyDisplay();
      renderVddBtns(); renderChip();
      return;
    }
    // Do not carry pending input, decoded frames or transfers across desktops.
    S.display = next;
    stats.display = next;
    S.frameGen += 1;
    S.gotFrame = false;
    releaseAll();
    if (S.pop === 'clip') setPop(null);
    for (const p of panes.values()) clearPane(p);
    if (next === 'ready') requestKey(true);
    fileManager.refresh();
    applyDisplay();
    renderToolbar(); renderChip();
  }
  /* 세션 정보를 다시 읽어 모니터 · 창 집합 · 화면 상태를 맞춤 ([다시 확인] · VDD 추가/제거 뒤) */
  async function refreshInfo(announce) {
    if (S.ended) return;
    const generation = S.frameGen, epoch = S.epoch, gen = winGen;
    let info = null;
    try { info = await ipc.getSessionInfo(sessionId, null); } catch (e) { if (announce) TD.toast(ipc.errText(e), 'err', { key: 'recheck' }); return; }
    if (!info || S.ended || generation !== S.frameGen || epoch !== S.epoch) return;
    if (Number.isFinite(info.epoch) && info.epoch < S.epoch) return;
    if (gen !== winGen || pendingWinIds || detaching) { refreshWindowSet(); return; }
    S.info = Object.assign({}, S.info, info, { activeMonitorId: S.activeMid });
    if (Array.isArray(info.openMonitorIds)) S.openIds = info.openMonitorIds.slice();
    const mine = Array.isArray(info.windowMonitors) ? info.windowMonitors : [];
    if (mine.length && (mine.length !== S.winIds.length || mine.some((x) => !S.winIds.includes(x)))) layoutPanes(splitOrder(mine));
    else if (!mons().length) layoutPanes([]);
    setDisplay(info.displayState || (mons().length ? 'ready' : 'waitingDisplay'), { uipi: !!info.uipiBlocked, epoch: info.epoch, controllable: info.controllable });
    syncShield(info);
    renderToolbar(); setTitle();
    if (announce && S.display === 'waitingDisplay') TD.toast(t('아직 원격 PC에 모니터가 없습니다'), 'warn', { key: 'recheck' });
  }

  // Keep file browsing available even when this session cannot send.
  const acceptsDrops = () => !TD.dialogOpen() && !picker.active() && !TD.monitorMenu.active();
  const hasCap = name => !!S.info?.capabilities?.includes(name);
  const canFile = () => !!S.info && !S.ended && !S.reconnecting && !S.info.viewOnly && canTransfer() && hasCap('fileTransfer');
  const fileManager = TD.fileManager.create({
    focusCanvas,
    sessionId, acceptsDrops, fmtSize, peerName: peerTitle,
    canRequest: () => hasCap('hostFilePicker'),
    canFile,
    sendBlock: () => S.info?.viewOnly ? t('파일 보내기 · 보기 전용') :
      S.ended || S.reconnecting || !canTransfer() ? transferHint('파일 보내기 · 원격 화면 대기 중') :
        t('파일 보내기 · 이 PC 미지원'),
    canRemoteReveal: () => canFile() && hasCap('remoteFileReveal'),
    revealBlock: () => {
      if (!S.info || S.ended || S.reconnecting || S.display === 'waitingDisplay') return transferHint('파일 보내기 · 원격 화면 대기 중');
      if (S.info.viewOnly) return t('보기 전용에서는 원격 폴더를 열 수 없습니다');
      if (!canFile()) return t('원격 PC가 잠금/보안 화면입니다');
      return hasCap('remoteFileReveal') ? '' : t('원격 PC 폴더 열기 · 상대 PC 앱을 업데이트하세요');
    },
    open: () => openFiles(false),
    close: closeFiles,
  });

  /* ---------- §11.4 자석 모드 (분리 뷰어 창 가장자리 16px 자동 붙이기 · 드래그 중 Alt 로 일시 해제) ---------- */
  function syncSnapBtn() {
    const b = $('#b-snap');
    b.setAttribute('aria-pressed', String(!!S.snap));
    b.setAttribute('aria-label', t('자석 모드'));
    b.dataset.tip = t(S.snap ? '자석 모드 켜짐' : '자석 모드 꺼짐') + ' · ' + t('붙이면 함께 이동 · {key}로 분리', { key: quick.viewerKey('detach') });
    if (S.snapBusy) b.setAttribute('aria-busy', 'true'); else b.removeAttribute('aria-busy');
  }
  $('#b-snap').addEventListener('click', async () => {
    if (S.snapBusy) return;
    const prev = S.snap, next = !S.snap;
    S.snap = next; S.snapBusy = true; syncSnapBtn();
    try {
      const r = await ipc.setMagneticSnap(next);
      if (r && typeof r.magneticSnap === 'boolean') S.snap = r.magneticSnap;
      TD.toast(S.snap ? t('자석 모드 켜짐') : t('자석 모드 꺼짐'), 'ok', { key: 'snap' });
    } catch (e) { S.snap = prev; TD.toast(t('자석 모드를 바꾸지 못했습니다') + ' · ' + ipc.errText(e), 'err', { key: 'snap' }); }
    S.snapBusy = false; syncSnapBtn();
  });
  $('#b-vadd').addEventListener('click', togglePop('vdd'));

  /* ---------- v1.1 호스트의 화면 공유 일시 중지 (Feature 3) ----------
   * 켜지면 남은 픽셀을 지우고 입력 · 팝오버 · 미확정 해상도 변경을 모두 내려놓습니다. 연결은 그대로 둡니다. */
  function setPrivacy(paused, epoch) {
    if (Number.isFinite(epoch)) { if (epoch < S.privacyEpoch) return; S.privacyEpoch = epoch; }
    const on = paused === true;
    if (S.info) S.info.privacyPaused = on;
    if (on === S.privacyPaused) return;
    S.privacyPaused = on;
    stats.privacyPaused = on;
    S.frameGen += 1;
    S.gotFrame = false;
    for (const p of panes.values()) clearPane(p);
    if (on) {
      releaseAll();
      cancelPaneDrag();
      if (S.pop === 'res' || S.pop === 'clip' || S.pop === 'vdd') setPop(null);
      hideConfirm();
      // 호스트는 가리기를 먼저 풀고 멈춥니다. 그 통보를 놓쳤어도 켜진 채로 두지 않음
      if (S.curtain.active) adoptCurtain({ active: false, reason: 'privacyPaused' }, 'event');
    } else if (!S.ended && !S.reconnecting) {
      requestKey(true);
      TD.toast(t('호스트가 화면 공유를 다시 시작했습니다'), 'ok', { key: 'privacy' });
    }
    fileManager.refresh();
    applyDisplay();
    renderToolbar(); renderChip(); renderVddBtns();
    if (!on) for (const p of panes.values()) pullFrame(p);
  }

  /* ---------- v1.1 호스트 화면 가리기 (Feature 2) ---------- */
  // 켤 수 없는 이유 / 켜져 있던 가리기가 풀린 이유 (호스트가 보낸 reason)
  const CURTAIN_BLOCK = {
    disabledByHost: '호스트가 화면 가리기를 허용하지 않았습니다 · 상대 PC의 설정 › 호스트 › 접속 보안에서 켤 수 있습니다',
    unsupportedOs: '상대 PC의 Windows 버전에서는 화면 가리기를 지원하지 않습니다',
    viewOnly: '보기 전용에서는 호스트 화면을 가릴 수 없습니다',
    secureDesktop: '보안 화면에서는 호스트 화면을 가릴 수 없습니다',
    privacyPaused: PAUSED_HINT,
    applyFailed: '원격 PC가 화면을 가리지 못했습니다',
  };
  const CURTAIN_LIFT = {
    localEscape: '호스트가 PC 앞에서 화면 가리기를 해제했습니다 (Ctrl+Alt+Shift+Esc)',
    secureDesktop: '보안 화면이 열려 호스트 화면 가리기가 해제되었습니다',
    privacyPaused: '호스트가 화면 공유를 일시 중지해 호스트 화면 가리기가 해제되었습니다',
    unsupportedOs: '상대 PC의 Windows 버전에서는 화면 가리기를 지원하지 않아 해제되었습니다',
    disabledByHost: '호스트가 화면 가리기 허용을 꺼서 해제되었습니다',
    viewOnly: '보기 전용으로 바뀌어 호스트 화면 가리기가 해제되었습니다',
    applyFailed: '원격 PC가 화면 가리기를 유지하지 못해 해제되었습니다',
  };
  const secureNow = () => S.display !== 'ready' || S.info?.activeDesktop !== 'default';
  function curtainBlock() {
    const i = S.info;
    if (!i || S.ended) return t('연결이 끝났습니다');
    if (!hasCap('hostCurtain')) return t('상대 PC가 호스트 화면 가리기를 지원하지 않습니다. TailnetDesk를 업데이트한 뒤 다시 연결하세요');
    if (S.reconnecting) return t('재연결 중');
    if (S.privacyPaused) return t(PAUSED_HINT);
    if (!S.curtain.allowed) return t(S.curtain.reason === 'unsupportedOs' ? CURTAIN_BLOCK.unsupportedOs : CURTAIN_BLOCK.disabledByHost);
    if (i.viewOnly) return t(CURTAIN_BLOCK.viewOnly);
    if (secureNow()) return t(CURTAIN_BLOCK.secureDesktop);
    return '';
  }
  let curtainNote = 0;
  const announceLift = (reason) => TD.toast(t(Object.hasOwn(CURTAIN_LIFT, reason) ? CURTAIN_LIFT[reason] : '호스트 화면 가리기가 해제되었습니다'), 'warn', { key: 'curtain-lift', ms: 7000 });
  /* source: 'event'(host-curtain-changed) · 'info'(세션 스냅숏) · 'command'(내 요청의 응답)
   * 내가 끈 것이 아닌데 풀렸으면 이유를 알립니다. 스냅숏이 먼저 오면 이유가 담긴 이벤트를 잠깐 기다립니다. */
  function adoptCurtain(next, source) {
    const was = S.curtain.active;
    if (typeof next.active === 'boolean') S.curtain.active = next.active;
    if (typeof next.allowed === 'boolean') S.curtain.allowed = next.allowed;
    if ('reason' in next) S.curtain.reason = next.reason || null;
    if (S.info) { S.info.hostCurtainActive = S.curtain.active; S.info.canHostCurtain = S.curtain.allowed; S.info.hostCurtainReason = S.curtain.reason; }
    const lost = was && !S.curtain.active;
    if (source === 'event') {
      const waiting = !!curtainNote;
      clearTimeout(curtainNote); curtainNote = 0;
      if ((lost || waiting) && !S.curtain.active && !S.curtain.busy && !S.ended) announceLift(next.reason);
    } else if (source === 'info' && lost && !S.curtain.busy && !S.ended) {
      clearTimeout(curtainNote);
      curtainNote = setTimeout(() => { curtainNote = 0; if (!S.ended && !S.curtain.active) announceLift(S.curtain.reason); }, 400);
    } else if (source === 'command') { clearTimeout(curtainNote); curtainNote = 0; }
    renderShield();
  }
  /* 세션 스냅숏(get_session_info · session-state)의 v1.1 필드 반영 — 필드가 없는 구버전 백엔드는 건드리지 않음 */
  function syncShield(info) {
    if (!info) return;
    const c = {};
    if (typeof info.hostCurtainActive === 'boolean') c.active = info.hostCurtainActive;
    if (typeof info.canHostCurtain === 'boolean') { c.allowed = info.canHostCurtain; c.reason = typeof info.hostCurtainReason === 'string' ? info.hostCurtainReason : null; }
    if ('active' in c || 'allowed' in c) adoptCurtain(c, 'info');
    if (typeof info.privacyPaused === 'boolean') setPrivacy(info.privacyPaused);
  }
  async function toggleCurtain() {
    if (!S.info || S.ended || S.curtain.busy) return;
    const want = !S.curtain.active;
    S.curtain.busy = true; renderShield();
    let r = null, err = null;
    try { r = await ipc.setRemoteHostCurtain(sessionId, want); } catch (e) { err = e; }
    S.curtain.busy = false;
    if (S.ended) return;
    if (err || !r) {
      TD.toast(t(want ? '호스트 화면을 가리지 못했습니다' : '호스트 화면 가리기를 해제하지 못했습니다') + ' · ' + shieldErr(err), 'err', { key: 'curtain' });
      renderShield();
      return;
    }
    adoptCurtain({ active: r.active === true, allowed: r.allowed === true, reason: typeof r.reason === 'string' ? r.reason : null }, 'command');
    if (want && S.curtain.active) TD.toast(t('호스트 화면을 가렸습니다 · 호스트는 Ctrl+Alt+Shift+Esc로 언제든 해제할 수 있습니다'), 'ok', { key: 'curtain' });
    else if (want) TD.toast(t('호스트 화면을 가리지 못했습니다') + ' · ' + t(Object.hasOwn(CURTAIN_BLOCK, r.reason) ? CURTAIN_BLOCK[r.reason] : CURTAIN_BLOCK.applyFailed), 'warn', { key: 'curtain' });
    else if (!S.curtain.active) TD.toast(t('호스트 화면 가리기를 해제했습니다'), 'info', { key: 'curtain' });
  }
  $('#b-curtain').addEventListener('click', guardDisabled($('#b-curtain'), toggleCurtain));
  /* 재연결 유예에 들어가면 호스트가 가리기를 풀고 미확정 해상도 변경을 되돌립니다 → 이 창도 바로 같은 상태로 */
  function dropShieldsForReconnect() {
    S.privacyEpoch = 0;
    clearTimeout(curtainNote); curtainNote = 0;
    if (S.curtain.active) {
      S.curtain.active = false;
      if (S.info) S.info.hostCurtainActive = false;
      TD.toast(t('연결이 끊겨 호스트 화면 가리기가 해제되었습니다'), 'warn', { key: 'curtain-lift', ms: 7000 });
    }
    if (R.pending) {
      hideConfirm();
      TD.toast(t('연결이 끊겨 확정하지 않은 해상도 변경을 되돌렸습니다'), 'warn', { key: 'res' });
    }
  }

  /* ---------- v1.1 원격 해상도 (Feature 1) ---------- */
  const MODE_CODES = {
    viewOnly: '보기 전용에서는 해상도를 바꿀 수 없습니다',
    secureDesktop: '보안 화면에서는 해상도를 바꿀 수 없습니다',
    privacyPaused: PAUSED_HINT,
    unknownMonitor: '원격 PC에서 이 모니터를 찾을 수 없습니다',
    unsupportedMode: '이 모니터가 지원하지 않는 해상도입니다',
    pendingConfirm: '먼저 해상도 변경을 유지할지 선택하세요',
    confirmTimeout: '확인하지 않아 이전 해상도로 되돌렸습니다',
    applyFailed: '원격 PC가 해상도를 적용하지 못했습니다',
  };
  const modeCodeText = (code, fallback) => t(Object.hasOwn(MODE_CODES, code) ? MODE_CODES[code] : fallback || '해상도를 바꾸지 못했습니다');
  /* 커맨드가 던진 오류 — [td:display.<code>] · [td:curtain.<code>] · [td:privacy.paused] 는 위 표의 문장으로 */
  function shieldErr(e) {
    const code = TD.i18n.code(ipc.rawErr(e)) || '';
    const [family, name] = code.split('.');
    if (family === 'privacy') return t(PAUSED_HINT);
    if (family === 'display' && Object.hasOwn(MODE_CODES, name)) return t(MODE_CODES[name]);
    if (family === 'curtain' && Object.hasOwn(CURTAIN_BLOCK, name)) return t(CURTAIN_BLOCK[name]);
    return ipc.errText(e);
  }
  const validMode = (m) => !!m && Number.isInteger(m.width) && Number.isInteger(m.height) && Number.isInteger(m.refreshHz) && m.width > 0 && m.height > 0 && m.refreshHz > 0;
  const sameMode = (a, b) => !!a && !!b && a.width === b.width && a.height === b.height && a.refreshHz === b.refreshHz;
  /* 화면에는 크기만 보입니다(주사율 표기 없음) → [현재] · [원본] · "이미 이 해상도" 는 크기로 비교하고, 주사율은 호스트에 보낼 때만 씁니다 */
  const sameSize = (a, b) => !!a && !!b && a.width === b.width && a.height === b.height;
  const modeKey = (m) => m.width + 'x' + m.height + '@' + m.refreshHz;
  const modeText = (m) => m.width + ' × ' + m.height;
  /* 크기마다 한 줄 (호스트가 이미 정리해 보내지만 구버전 호스트 대비): 현재 모드 > 원본 모드 > 60Hz > 60 초과 중 가장 낮은 것 > 60 미만 중 가장 높은 것.
   * 줄 순서는 호스트 목록에서 그 크기가 처음 나온 자리 그대로 */
  function uniqueModes(modes, current, original) {
    const rank = (m) => (sameMode(m, current) ? -2 : sameMode(m, original) ? -1 : m.refreshHz === 60 ? 0 : m.refreshHz > 60 ? m.refreshHz : 100000 - m.refreshHz);
    const best = new Map();
    for (const m of (Array.isArray(modes) ? modes : []).filter(validMode)) {
      const key = m.width + 'x' + m.height, kept = best.get(key);
      if (!kept || rank(m) < rank(kept)) best.set(key, m);
    }
    return Array.from(best.values());
  }
  const newRequestId = () => crypto.randomUUID().replaceAll('-', '');
  function resBlock() {
    const i = S.info;
    if (!i || S.ended) return t('연결이 끝났습니다');
    if (!hasCap('displayMode')) return t('상대 PC가 해상도 변경을 지원하지 않습니다. TailnetDesk를 업데이트한 뒤 다시 연결하세요');
    if (S.reconnecting) return t('재연결 중');
    if (S.privacyPaused) return t(PAUSED_HINT);
    if (i.viewOnly) return t(MODE_CODES.viewOnly);
    if (!mons().length || S.display === 'waitingDisplay') return t('원격 PC에 연결된 모니터가 없습니다');
    if (secureNow()) return t(MODE_CODES.secureDesktop);
    return '';
  }
  /* 내 화면에 맞추기 — 목표 크기(물리 픽셀): 전체화면이면 내 모니터, 창이면 활성 패널(최소 640×480 · 내 모니터 이하) */
  function matchTarget() {
    const dpr = window.devicePixelRatio || 1;
    const sw = Math.max(1, Math.round(screen.width * dpr)), sh = Math.max(1, Math.round(screen.height * dpr));
    if (S.fullscreen || document.fullscreenElement) return { width: sw, height: sh };
    const p = activePane();
    const box = p ? p.el.getBoundingClientRect() : { width: innerWidth, height: innerHeight };
    return { width: Math.min(sw, Math.max(640, Math.round(box.width * dpr))), height: Math.min(sh, Math.max(480, Math.round(box.height * dpr))) };
  }
  /* 계약 §3 Feature 1 의 결정적 선택: 1) 크기가 정확히 같은 모드 2) 점수 최소
   * 점수 = |종횡비 차| × 10000 + (목표보다 크면 500) + (가로 · 세로 상대 오차 합) × 1000 — 동점이면 목록에서 먼저 나온 모드
   * 같은 크기에 주사율이 여럿이면 60Hz, 없으면 현재 주사율에 가장 가까운 것 */
  function pickMode(modes, tw, th, current) {
    const list = (Array.isArray(modes) ? modes : []).filter(validMode);
    if (!list.length || !(tw > 0) || !(th > 0)) return null;
    const refresh = (set) => {
      const sixty = set.find((m) => m.refreshHz === 60);
      if (sixty) return sixty;
      const want = validMode(current) ? current.refreshHz : 60;
      return set.reduce((best, m) => (Math.abs(m.refreshHz - want) < Math.abs(best.refreshHz - want) ? m : best));
    };
    const exact = list.filter((m) => m.width === tw && m.height === th);
    if (exact.length) return refresh(exact);
    let best = null, bestScore = Infinity;
    for (const m of list) {
      const score = Math.abs(m.width / m.height - tw / th) * 10000 + (m.width > tw || m.height > th ? 500 : 0)
        + (Math.abs(m.width - tw) / tw + Math.abs(m.height - th) / th) * 1000;
      if (score < bestScore) { best = m; bestScore = score; }
    }
    return refresh(list.filter((m) => m.width === best.width && m.height === best.height));
  }
  /* 결과(응답 · 이벤트 공용)에서 모니터별 사실만 기록 */
  const modeSig = (r) => [r.requestId, r.ok === true, r.pendingConfirm === true, r.reverted === true, r.code || ''].join('|');
  function noteResult(mid, r) {
    if (!r) return;
    R.seen.push(modeSig(r));
    if (R.seen.length > 32) R.seen.shift();
    if (typeof r.hasOriginal === 'boolean') R.hasOriginal.set(mid, r.hasOriginal);
    if (r.ok && r.requestId) R.lastRequest.set(mid, r.requestId);
    if (R.data && R.data.mid === mid && validMode(r.current)) {
      R.data.current = r.current;
      if (r.hasOriginal === false) R.data.original = null;
    }
    // 가져오는 중이던 목록은 이 결과보다 오래됐을 수 있음 → 버리고 다시 받음
    if (R.loading && R.mid === mid) loadModes();
  }
  async function loadModes() {
    const mid = S.activeMid, token = ++R.token;
    if (R.mid !== mid) R.data = null;
    R.mid = mid; R.loading = true; R.error = '';
    renderRes();
    let r = null, err = null;
    try { r = await ipc.listRemoteDisplayModes(sessionId, mid); } catch (e) { err = e; }
    if (token !== R.token) return;
    R.loading = false;
    if (err) R.error = shieldErr(err);
    else if (!r || !r.ok) R.error = modeCodeText(r && r.code, '해상도 목록을 가져오지 못했습니다');
    else {
      const current = validMode(r.current) ? r.current : null, original = validMode(r.original) ? r.original : null;
      R.data = { mid, modes: uniqueModes(r.modes, current, original).slice(0, 64), current, original };
      R.hasOriginal.set(mid, !!original && !sameMode(original, current));
    }
    renderRes();
    // 키보드로 열었으면 목록이 온 뒤 현재 모드로 포커스
    const box = $('#res-pop');
    if (S.pop === 'res' && OV.kb && document.activeElement === popButton('res')) {
      const first = box.querySelector('[aria-current="true"]:enabled, button:enabled');
      if (first) first.focus({ preventScroll: true });
    }
    const now = box.querySelector('[aria-current="true"]');
    if (S.pop === 'res' && now) now.scrollIntoView({ block: 'nearest' });
  }
  function renderRes() {
    if (S.pop !== 'res') return;
    if (R.mid !== S.activeMid && !R.loading) { loadModes(); return; }
    const box = $('#res-pop');
    const m = monById(R.mid);
    const d = R.data && R.data.mid === R.mid ? R.data : null;
    const cur = d && d.current;
    const locked = R.busy || !!R.pending;
    const note = (text, id) => h('p', { class: 'monitor-note', id, text });
    const rows = [
      h('div', { class: 'pp-h' }, [h('strong', { text: t('원격 해상도') })]),
      h('div', { class: 'res-cur', id: 'res-cur' }, [
        h('span', { class: 'ell', text: m ? monName(m) : t('모니터') }),
        h('span', { class: 'res-now', id: 'res-now', text: cur ? modeText(cur) : m ? m.width + ' × ' + m.height : '—' }),
      ]),
    ];
    if (R.loading && !d) rows.push(note(t('해상도 목록을 가져오는 중…'), 'res-note'));
    else if (R.error) rows.push(note(R.error, 'res-note'), h('button', { type: 'button', class: 'btn', id: 'res-retry', data: { v: 'retry' }, text: t('다시 시도'), on: { click: () => loadModes() } }));
    if (d) {
      const target = matchTarget();
      rows.push(h('button', {
        type: 'button', class: 'btn res-match', id: 'res-match', disabled: locked || !d.modes.length, data: { v: 'match' },
        attrs: { 'data-tip': t('이 창(전체화면이면 내 모니터) 크기에 가장 가까운 해상도로 바꿉니다') + '\n' + target.width + ' × ' + target.height },
        on: { click: matchViewer },
      }, [TD.icon('scale-fit', true), h('span', { text: t('내 화면에 맞추기') })]));
      rows.push(h('div', { class: 'res-list', id: 'res-list', attrs: { role: 'group', 'aria-label': t('지원 해상도') } }, d.modes.map((mode) => {
        const on = sameSize(mode, cur), orig = !on && sameSize(mode, d.original);
        return h('button', {
          type: 'button', class: 'btn ghost monitor-choice res-mode', disabled: locked, data: { v: modeKey(mode) },
          attrs: { 'aria-current': on ? 'true' : null },
          on: { click: () => (on ? TD.toast(t('이미 이 해상도입니다') + ' · ' + modeText(mode), 'info', { key: 'res' }) : changeMode(R.mid, mode)) },
        }, [h('span', { text: modeText(mode) }), h('span', { class: 'res-tag', text: on ? t('현재') : orig ? t('원본') : '' })]);
      })));
      if (R.hasOriginal.get(R.mid)) rows.push(h('div', { class: 'monitor-section' }, [h('button', {
        type: 'button', class: 'btn', id: 'res-restore', disabled: R.busy, data: { v: 'restore' },
        attrs: { 'data-tip': d.original ? t('연결하기 전 해상도로 되돌립니다') + '\n' + modeText(d.original) : t('연결하기 전 해상도로 되돌립니다') },
        on: { click: restoreOriginal },
      }, [TD.icon('retry', true), h('span', { text: t('원본 해상도 복원') })])]));
      if (R.pending) rows.push(note(t(MODE_CODES.pendingConfirm), 'res-lock'));
      else rows.push(note(t('바꾼 뒤 15초 안에 [유지]를 누르지 않으면 자동으로 되돌립니다 · 연결이 끝나면 원본으로 복원됩니다'), 'res-help'));
    }
    const old = $('#res-list', box);
    const top = old ? old.scrollTop : 0;
    updateChoices(box, rows);
    const list = $('#res-list', box);
    if (list && top) list.scrollTop = top;
  }
  $('#b-res').addEventListener('click', guardDisabled($('#b-res'), togglePop('res')));
  function matchViewer() {
    const d = R.data;
    if (!d || d.mid !== R.mid) return;
    const target = matchTarget();
    const pick = pickMode(d.modes, target.width, target.height, d.current);
    stats.lastMatch = { target, pick };
    if (!pick) { TD.toast(t('맞출 수 있는 해상도가 없습니다'), 'warn', { key: 'res' }); return; }
    if (sameSize(pick, d.current)) { TD.toast(t('이미 내 화면에 가장 잘 맞는 해상도입니다') + ' · ' + modeText(pick), 'info', { key: 'res' }); return; }
    changeMode(R.mid, pick);
  }
  async function changeMode(mid, mode) {
    if (R.busy) return;
    const block = resBlock();
    if (block) { TD.toast(block, 'warn', { key: 'res' }); return; }
    if (R.pending) { TD.toast(t(MODE_CODES.pendingConfirm), 'warn', { key: 'res' }); return; }
    const keyboard = OV.kb || !!document.activeElement?.matches(':focus-visible');
    R.busy = true; renderRes();
    let r = null, err = null;
    try { r = await ipc.setRemoteDisplayMode(sessionId, mid, mode.width, mode.height, mode.refreshHz); } catch (e) { err = e; }
    R.busy = false;
    if (S.ended) return;
    if (err || !r) TD.toast(t('해상도를 바꾸지 못했습니다') + ' · ' + shieldErr(err), 'err', { key: 'res' });
    else {
      noteResult(mid, r);
      if (r.ok && r.pendingConfirm && !S.privacyPaused && !S.reconnecting) {
        if (S.pop === 'res') setPop(null);
        showConfirm(mid, r, mode, keyboard);
      } else if (r.ok) TD.toast(t('해상도를 바꿨습니다') + ' · ' + modeText(validMode(r.current) ? r.current : mode), 'ok', { key: 'res' });
      else TD.toast(t('해상도를 바꾸지 못했습니다') + ' · ' + modeCodeText(r.code), r.code === 'pendingConfirm' ? 'warn' : 'err', { key: 'res' });
    }
    flushModeEvents();
    renderShield();
  }
  async function restoreOriginal() {
    const mid = R.mid;
    if (R.busy) return;
    const block = resBlock();
    if (block) { TD.toast(block, 'warn', { key: 'res' }); return; }
    const mine = R.pending && R.pending.mid === mid ? R.pending : null;
    R.busy = true; renderRes();
    let r = null, err = null;
    try { r = await ipc.revertRemoteDisplayMode(sessionId, mid, (mine && mine.requestId) || R.lastRequest.get(mid) || newRequestId(), true); } catch (e) { err = e; }
    R.busy = false;
    if (S.ended) return;
    if (err || !r) TD.toast(t('원본 해상도로 복원하지 못했습니다') + ' · ' + shieldErr(err), 'err', { key: 'res' });
    else {
      noteResult(mid, r);
      if (r.ok) {
        if (mine && R.pending === mine) hideConfirm();
        TD.toast(t('원본 해상도로 복원했습니다') + (validMode(r.current) ? ' · ' + modeText(r.current) : ''), 'ok', { key: 'res' });
      } else TD.toast(t('원본 해상도로 복원하지 못했습니다') + ' · ' + modeCodeText(r.code), 'err', { key: 'res' });
    }
    flushModeEvents();
    renderShield();
  }
  /* 유지 / 되돌리기 확인 띠 — 요청한 창에만 뜹니다. 0초가 되면 호스트의 되돌림 통보를 기다립니다. */
  const confirmEl = $('#res-confirm');
  function showConfirm(mid, r, mode, keyboard) {
    hideConfirm(false);
    const secs = Number.isFinite(r.confirmSecs) && r.confirmSecs > 0 ? Math.ceil(r.confirmSecs) : 15;
    R.pending = { requestId: r.requestId, mid, mode: validMode(r.current) ? r.current : mode, secs, deadline: performance.now() + secs * 1000, acting: false, expired: false };
    const keep = h('button', { class: 'btn sm primary', type: 'button', id: 'res-keep', on: { click: () => resolveConfirm(true) } });
    const revert = h('button', { class: 'btn sm', type: 'button', id: 'res-revert', on: { click: () => resolveConfirm(false) } });
    confirmEl.replaceChildren(
      h('div', { class: 'rc-msg', attrs: { role: 'status' } }, [h('strong', { id: 'res-confirm-title' }), h('span', { class: 'rc-sub', id: 'res-confirm-sub' })]),
      h('span', { class: 'rc-count', id: 'res-count', attrs: { 'aria-hidden': 'true' } }),
      h('div', { class: 'rc-acts' }, [keep, revert]),
      h('progress', { class: 'rc-bar', id: 'res-bar', attrs: { max: '1000', value: '1000', 'aria-hidden': 'true' } }),
    );
    confirmEl.hidden = false;
    renderConfirm();
    tickConfirm();
    R.timer = setInterval(tickConfirm, 200);
    if (keyboard) keep.focus({ preventScroll: true }); else focusCanvas();
  }
  function renderConfirm() {
    const p = R.pending;
    if (!p || confirmEl.hidden) return;
    confirmEl.setAttribute('aria-label', t('해상도 변경 확인'));
    setText($('#res-confirm-title'), t('이 해상도를 유지할까요?'));
    setText($('#res-confirm-sub'), p.expired ? t('이전 해상도로 되돌리는 중…')
      : modeText(p.mode) + ' · ' + t('{n}초 안에 선택하지 않으면 이전 해상도로 되돌립니다', { n: p.secs }));
    const keep = $('#res-keep'), revert = $('#res-revert');
    setText(keep, t('유지')); setText(revert, t('되돌리기'));
    keep.dataset.tip = t('이 해상도를 계속 사용합니다');
    revert.dataset.tip = t('이전 해상도로 되돌립니다 · Esc');
    keep.disabled = revert.disabled = p.acting || p.expired;
    confirmEl.classList.toggle('busy', p.acting || p.expired);
  }
  function tickConfirm() {
    const p = R.pending;
    if (!p) return;
    const left = Math.max(0, p.deadline - performance.now());
    setText($('#res-count'), Math.ceil(left / 1000) + 's');
    $('#res-bar').value = Math.round((left / (p.secs * 1000)) * 1000);
    if (left > 0 || p.expired) return;
    p.expired = true;
    renderConfirm();
    // 호스트의 confirmTimeout 통보가 오지 않아도 띠를 남겨 두지 않음
    R.grace = setTimeout(() => {
      if (R.pending !== p) return;
      hideConfirm();
      TD.toast(t(MODE_CODES.confirmTimeout), 'warn', { key: 'res' });
      refreshInfo(false);
    }, 4000);
  }
  function hideConfirm(refocus = true) {
    clearInterval(R.timer); R.timer = 0;
    clearTimeout(R.grace); R.grace = 0;
    R.pending = null;
    if (confirmEl.hidden) return;
    const focused = confirmEl.contains(document.activeElement);
    confirmEl.hidden = true;
    confirmEl.replaceChildren();
    if (focused && refocus) focusCanvas();
    if (S.pop === 'res') renderRes();
  }
  /* 유지 / 되돌리기가 거절됐지만 호스트의 미확정 변경은 살아 있는 응답: 끝난 것으로 보는 코드는 confirmTimeout(이미 되돌림) · unknownMonitor(모니터 사라짐)뿐 */
  const softReject = (r) => !!r && !r.ok && !r.reverted && r.code !== 'confirmTimeout' && r.code !== 'unknownMonitor';
  async function resolveConfirm(keep) {
    const p = R.pending;
    if (!p || p.acting || p.expired || R.busy) return;
    // 누른 버튼은 요청 동안 비활성이 되어 포커스를 잃음 → 띠가 남으면 그 버튼으로 되돌려 Enter · Esc 로 다시 시도할 수 있게 함
    const pressed = confirmEl.contains(document.activeElement) ? document.activeElement : null;
    const retry = () => {
      p.acting = false; renderConfirm();
      if (pressed && pressed.isConnected && (document.activeElement === document.body || confirmEl.contains(document.activeElement))) pressed.focus({ preventScroll: true });
    };
    p.acting = true; R.busy = true; renderConfirm();
    let r = null, err = null;
    try {
      r = keep ? await ipc.confirmRemoteDisplayMode(sessionId, p.mid, p.requestId)
        : await ipc.revertRemoteDisplayMode(sessionId, p.mid, p.requestId, false);
    } catch (e) { err = e; }
    R.busy = false;
    if (S.ended) return;
    if (R.pending === p && (err || !r)) {
      retry();
      TD.toast(t(keep ? '해상도를 확정하지 못했습니다' : '해상도를 되돌리지 못했습니다') + ' · ' + shieldErr(err), 'err', { key: 'res' });
    } else if (r) {
      noteResult(p.mid, r);
      if (R.pending === p && softReject(r)) {
        // 호스트가 이번 요청만 거절함(잠깐의 보안 화면 등) — 미확정 변경과 15초 타이머는 그대로이므로 띠를 남겨 다시 누를 수 있게 함
        retry();
        TD.toast(modeCodeText(r.code, keep ? '해상도를 확정하지 못했습니다' : '해상도를 되돌리지 못했습니다'), 'warn', { key: 'res' });
      } else if (R.pending === p) {
        hideConfirm();
        if (r.ok && keep) TD.toast(t('해상도를 유지합니다') + ' · ' + modeText(validMode(r.current) ? r.current : p.mode), 'ok', { key: 'res' });
        else if (r.ok) TD.toast(t('이전 해상도로 되돌렸습니다') + (validMode(r.current) ? ' · ' + modeText(r.current) : ''), 'info', { key: 'res' });
        else TD.toast(modeCodeText(r.code, keep ? '해상도를 확정하지 못했습니다' : '해상도를 되돌리지 못했습니다'), 'warn', { key: 'res' });
      }
    }
    flushModeEvents();
    renderShield();
  }
  /* tailnet://display-mode-changed — 내 요청의 응답과 같은 내용이면 건너뛰고, 호스트가 스스로 되돌린 경우(시간 초과 등)만 알림 */
  function onModeEvent(ev) {
    if (!ev || ev.sessionId !== sessionId || S.ended) return;
    if (ev.monitorId != null && !inWin(ev.monitorId)) return;
    if (R.busy) { R.queue.push(ev); return; }
    if (R.seen.includes(modeSig(ev))) return;
    noteResult(ev.monitorId, ev);
    const p = R.pending;
    // 코드가 붙은 일시 거절의 메아리는 띠를 닫지 않음 (코드 없는 실패 통보는 이전처럼 시간 초과로 처리)
    if (p && p.requestId === ev.requestId && !(ev.ok && ev.pendingConfirm) && !(ev.code && softReject(ev))) {
      hideConfirm();
      if (ev.ok && !ev.reverted) TD.toast(t('해상도를 유지합니다') + ' · ' + modeText(validMode(ev.current) ? ev.current : p.mode), 'ok', { key: 'res' });
      else if (ev.ok) TD.toast(t('이전 해상도로 되돌렸습니다') + (validMode(ev.current) ? ' · ' + modeText(ev.current) : ''), 'info', { key: 'res' });
      else if (ev.code === 'privacyPaused') TD.toast(t('호스트가 화면 공유를 일시 중지해 해상도 변경을 되돌렸습니다'), 'warn', { key: 'res' });
      else if (ev.code === 'confirmTimeout' || !ev.code) TD.toast(t(MODE_CODES.confirmTimeout), 'warn', { key: 'res' });
      else TD.toast(t('이전 해상도로 되돌렸습니다') + ' · ' + modeCodeText(ev.code), 'warn', { key: 'res' });
    }
    renderShield();
  }
  function flushModeEvents() {
    for (const ev of R.queue.splice(0)) onModeEvent(ev);
  }
  /* 툴바 두 버튼의 이름(언어가 바뀌면 다시) · 상태(비활성 이유 · 눌림) */
  function labelShield() {
    $('#b-res').setAttribute('aria-label', t('원격 해상도'));
    $('#b-curtain').setAttribute('aria-label', t('호스트 화면 가리기'));
    $('#res-pop').setAttribute('aria-label', t('원격 해상도'));
    confirmEl.setAttribute('aria-label', t('해상도 변경 확인'));
    if (!S.info) { $('#b-res').dataset.tip = t('원격 해상도'); $('#b-curtain').dataset.tip = t('호스트 화면 가리기'); }
  }
  function renderShield() {
    if (!S.info) return;
    const res = $('#b-res'), cur = $('#b-curtain');
    const m = monById(S.activeMid);
    const rb = resBlock();
    setDisabled(res, !!rb, t('원격 해상도') + ' · ' + rb, t('원격 해상도') + (m ? ' · ' + m.width + ' × ' + m.height : ''));
    if (rb && S.pop === 'res') setPop(null);
    // 켜져 있는 가리기는 언제든 끌 수 있어야 함
    const cb = S.curtain.active && !S.ended ? '' : curtainBlock();
    cur.setAttribute('aria-pressed', String(S.curtain.active));
    setDisabled(cur, !!cb, t('호스트 화면 가리기') + ' · ' + cb,
      S.curtain.active ? t('호스트 화면 가리는 중 · 눌러서 해제') : t('호스트 화면 가리기') + ' · ' + t('원격 PC의 실제 모니터를 검게 가립니다'));
    if (S.curtain.busy) cur.setAttribute('aria-busy', 'true'); else cur.removeAttribute('aria-busy');
    if (S.pop === 'res') renderRes();
    renderConfirm();
  }
  labelShield();

  /* ---------- 프레임 수신 & 디코딩 (패널별) ---------- */
  function sizeCanvas(p, w, hgt) {
    if (p.canvas.width !== w || p.canvas.height !== hgt) {
      p.canvas.width = w;
      p.canvas.height = hgt;
      syncActualSize(p);
      p.rect = null;
    }
  }
  const currentFrame = (p, gen) => gen === S.frameGen && S.display === 'ready' && !S.privacyPaused && !S.ended && !S.reconnecting && panes.get(p.mid) === p;
  async function render(p, buf, gen) {
    if (!currentFrame(p, gen)) return;
    let f;
    try { f = TD.frame.parseFrame(buf); }
    catch (e) { if (!p.h264) p.needsBaseline = true; throw e; }
    if (f.monitorId !== p.mid) return; // 다른 모니터 프레임은 절대 이 패널에 그리지 않음
    if (f.codec === TD.frame.CODEC.H264) {
      p.h264Gen = gen;
      p.needsBaseline = false; // The sink drops deltas itself until it gets a keyframe.
      if (!p.h264) p.h264 = new TD.frame.H264Sink((frame) => {
        if (!currentFrame(p, p.h264Gen)) return;
        sizeCanvas(p, frame.displayWidth, frame.displayHeight);
        p.ctx.drawImage(frame, 0, 0, p.canvas.width, p.canvas.height);
        markFrame(p);
      }, () => {
        if (panes.get(p.mid) === p && !S.ended && !S.reconnecting) requestKey(true, p.mid);
      });
      const waiting = p.h264.waitKey;
      // Losing a reference after successful decoding starts a new recovery.
      if (!p.h264.feed(f)) requestKey(!waiting, p.mid);
      return;
    }
    if (p.h264) { p.h264.close(); p.h264 = null; }
    // After a lost or broken tile frame the canvas is stale, so deltas wait for a full keyframe.
    if ((!p.gotFrame || p.needsBaseline) && !f.isKeyframe) { requestKey(false, p.mid); return; }
    try {
      const rects = await TD.frame.decodeRects(f, { inPlace: true });
      if (!currentFrame(p, gen)) return;
      if (f.isKeyframe) sizeCanvas(p, f.width, f.height);
      else if (p.canvas.width !== f.width || p.canvas.height !== f.height) { requestKey(false, p.mid); return; }
      for (const r of rects) p.ctx.putImageData(new ImageData(r.rgba, r.width, r.height), r.x, r.y);
    } catch (e) {
      if (currentFrame(p, gen)) p.needsBaseline = true;
      throw e;
    }
    if (f.isKeyframe) p.needsBaseline = false;
    markFrame(p);
  }
  function markFrame(p) {
    const firstFrame = !p.gotFrame;
    if (firstFrame) { p.gotFrame = true; p.el.classList.remove('waiting'); }
    if (!S.gotFrame) { S.gotFrame = true; stage.classList.remove('waiting'); if (!S.reconnecting && !S.ended && S.display === 'ready' && !S.privacyPaused) card(null); }
    if (firstFrame) { renderMoveButton(); renderChip(); }
    const now = performance.now();
    S.ft[S.fti] = now; S.fti = (S.fti + 1) % FT_N;
    S.lastFrameAt = now;
    stats.framesDrawn += 1;
  }
  function requestKey(force, mid = null) {
    // A decoder in error backoff drops every frame, keyframes included.
    if (!force && panes.get(mid)?.h264?.held()) return;
    const key = mid != null ? mid : 'all';
    const now = performance.now();
    const last = S.keyAsked.has(key) ? S.keyAsked.get(key) : -Infinity;
    const retryMs = panes.get(mid)?.h264?.waitKey ? 200 : 1000;
    if (force || now - last >= retryMs) {
      S.keyAsked.set(key, now);
      ipc.sendSessionControl(sessionId, { kind: 'requestKeyframe' }).catch(() => {});
    }
  }

  const toArrayBuffer = (buf) => (buf instanceof ArrayBuffer ? buf
    : buf && buf.buffer instanceof ArrayBuffer ? buf.buffer.slice(buf.byteOffset, buf.byteOffset + buf.byteLength) : null);

  // A reply can be lost for good. Give up on it so the pane does not stay busy.
  // Polling consumes the queue, so a late reply is dropped and never drawn.
  const pollLost = new Error('frame: poll timed out');
  function pollFrame(mid) {
    let timer;
    const limit = new Promise((_, reject) => { timer = setTimeout(() => reject(pollLost), POLL_TIMEOUT_MS); });
    return Promise.race([ipc.pollViewerFrame(sessionId, mid), limit]).finally(() => clearTimeout(timer));
  }
  function recovered(p) { p.failures = 0; p.failSince = 0; p.retryAt = 0; }

  // A window that cannot show frames must not keep its native stream alive. Closing it is
  // the only per-window release: the backend ends the session when the last window goes
  // and leaves other windows alone. The delay keeps the card readable.
  function failFrames(sub) {
    if (S.ended) return;
    ended(() => ({ title: t('화면을 받을 수 없습니다'), sub: sub(), actions: [againBtn, closeBtn] }));
    setTimeout(closeWindow, CLOSE_FAILED_MS);
  }
  /* Tauri's JSON fallback sends each frame as a number array, many times its size,
     until the page reloads. Stop at once and reload this window a single time. */
  function onIpcFallback() {
    if (S.ipcFallback || S.ended) return;
    S.ipcFallback = true;
    console.warn('frame: IPC fallback');
    let reload = false;
    try {
      reload = !sessionStorage.getItem(IPC_RELOAD_KEY);
      if (reload) sessionStorage.setItem(IPC_RELOAD_KEY, '1');
    } catch (e) { reload = false; }
    if (reload) { releaseAll(); location.reload(); }
    else failFrames(() => '');
  }

  // A single notification can cover a full native FIFO.
  async function pullFrame(p) {
    if (!p || document.hidden || S.ipcFallback || !currentFrame(p, S.frameGen)) return;
    if (p.pulling) { p.pendingPull = 1; return; }
    if (performance.now() < p.retryAt) return; // The watchdog retries after the backoff.
    p.pulling = true;
    let gen = S.frameGen;
    try {
      // Collapse synchronous signals before polling. A signal during IPC may
      // arrive after the native queue was sampled, even if this read is empty.
      await Promise.resolve();
      gen = S.frameGen;
      p.pendingPull = 0;
      for (let reads = 0; reads < TD.frame.MAX_DECODE_QUEUE && !document.hidden && currentFrame(p, gen); ++reads) {
        const signaled = p.pendingPull;
        p.pendingPull = 0;
        const reply = await pollFrame(p.mid);
        if (Array.isArray(reply)) { onIpcFallback(); return; }
        const ab = toArrayBuffer(reply);
        p.lastRead = performance.now();
        if (!ab?.byteLength) {
          recovered(p);
          break;
        }
        await render(p, ab, gen);
        // Keep signals from earlier reads until an empty poll confirms the tail.
        p.pendingPull ||= signaled;
        recovered(p);
      }
      if (p.pendingPull) setTimeout(() => { if (p.pendingPull && !p.pulling) pullFrame(p); }, 0);
    } catch (e) {
      if (panes.get(p.mid) !== p || detaching || !targetIds().includes(p.mid)) return;
      const now = performance.now();
      // Failures from before a desktop or connection change do not count.
      if (p.failGen !== gen) { recovered(p); p.failGen = gen; }
      if (e === pollLost) {
        // The lost reply may have carried a frame that later deltas depend on.
        p.needsBaseline = true;
        if (p.h264) { p.h264.close(); p.h264 = null; }
      }
      p.failures += 1;
      p.failSince ||= now;
      p.retryAt = now + Math.min(RETRY_MAX_MS, RETRY_MIN_MS * 2 ** Math.min(p.failures - 1, 5));
      if (p.failures % 10 === 1) console.warn('frame', TD.i18n.code(ipc.rawErr(e)) || 'error');
      requestKey(p.failures === 1 || e === pollLost, p.mid);
      if (now - p.failSince >= FAIL_LIMIT_MS && !S.reconnecting) failFrames(() => ipc.errText(e));
    } finally { p.pulling = false; }
  }
  function frameWatchdog() {
    watchdogTimer = 0;
    if (S.ended) return;
    const now = performance.now();
    for (const p of panes.values()) {
      if (document.hidden || !currentFrame(p, S.frameGen) || p.pulling || now - p.lastRead < 200) continue;
      // A dropped final delta may leave no further events to retry recovery.
      if (p.h264?.waitKey || p.needsBaseline) requestKey(false, p.mid);
      stats.backupPulls++;
      pullFrame(p);
    }
    watchdogTimer = setTimeout(frameWatchdog, 250);
  }
  chipTimer = setInterval(renderChip, 500);

  /* ---------- 입력 (패널별 좌표 → 그 패널의 monitorId) ---------- */
  // Preserve FIFO across resets. Only explicit key cleanup can cross a generation boundary.
  let inputTail = Promise.resolve(), pendingMotion = null;
  function queueInput(invoke, cleanup = false) {
    pendingMotion = null; // Never combine motion across a key, button, command or release.
    const gen = S.inputGen;
    const pending = inputTail.then(() => (cleanup || gen === S.inputGen) ? invoke() : false);
    inputTail = pending.catch(() => {}); // Report failures to the caller without blocking later input.
    return pending;
  }
  function send(event) {
    return queueInput(() => ipc.sendSessionInput(sessionId, event), event.kind === 'releaseAllKeys')
      .catch((e) => { if (!S.ended) console.warn('input', TD.i18n.code(ipc.rawErr(e)) || 'error'); });
  }
  function invalidateInput() {
    S.inputGen += 1;
    pendingMotion = null;
    clearTimeout(S.move.timer);
    S.move.timer = null;
    S.move.queued = null;
    K.held.clear(); K.swallow.clear();
    S.pressed.clear(); S.buttons.clear();
  }
  async function releaseAll() {
    invalidateInput();
    if (!S.info || S.info.viewOnly || S.ended || S.reconnecting) return;
    await send({ kind: 'releaseAllKeys' });
  }
  function contentRect(p) {
    const r = p.canvas.getBoundingClientRect();
    if (S.scale !== 'fit') return r;
    if (!r.width || !r.height || !p.canvas.width || !p.canvas.height) return { left: r.left, top: r.top, width: 0, height: 0 };
    const sc = Math.min(r.width / p.canvas.width, r.height / p.canvas.height);
    const w = p.canvas.width * sc, hh = p.canvas.height * sc;
    return { left: r.left + (r.width - w) / 2, top: r.top + (r.height - hh) / 2, width: w, height: hh };
  }
  function norm(e, p) {
    const r = p.rect || contentRect(p);
    if (!r.width || !r.height) return { px: e.clientX, py: e.clientY, x: 0, y: 0, inside: false, mid: p.mid };
    p.rect = r;
    const x = (e.clientX - r.left) / r.width, y = (e.clientY - r.top) / r.height;
    if (!Number.isFinite(x) || !Number.isFinite(y)) return { px: e.clientX, py: e.clientY, x: 0, y: 0, inside: false, mid: p.mid };
    return { px: e.clientX, py: e.clientY, x: Math.min(1, Math.max(0, x)), y: Math.min(1, Math.max(0, y)), inside: x >= 0 && x <= 1 && y >= 0 && y <= 1, mid: p.mid };
  }
  function mergeMotion(last, pane, point, follow) {
    if (!last || last.pane !== pane || last.follow?.kind !== follow?.kind) return false;
    if (!follow) {
      last.point = point;
      stats.movesMerged++;
      return true;
    }
    if (follow.kind !== 'mouseWheel' || !pane || last.point.mid !== point.mid ||
        Math.abs(last.point.px - point.px) > 1 || Math.abs(last.point.py - point.py) > 1) return false;
    const { deltaX: dx, deltaY: dy } = last.follow;
    if (Math.sign(dx) !== Math.sign(follow.deltaX) || Math.sign(dy) !== Math.sign(follow.deltaY)) return false;
    const x = dx + follow.deltaX, y = dy + follow.deltaY;
    if (x < -32768 || x > 32767 || y < -32768 || y > 32767) return false;
    last.point = point;
    last.follow.deltaX = x;
    last.follow.deltaY = y;
    stats.wheelsMerged++;
    return true;
  }
  function sendMove(point, follow, press) {
    S.move.last = performance.now();
    S.move.queued = null;
    const generation = S.inputGen, pane = panes.get(point.mid);
    if (mergeMotion(pendingMotion, pane, point, follow)) return;
    const entry = { pane, point, follow };
    const current = () => generation === S.inputGen && canInput() && pane?.gotFrame && panes.get(point.mid) === pane;
    const request = queueInput(async () => {
      if (entry === pendingMotion) pendingMotion = null;
      if (!current()) return;
      const n = entry.point;
      stats.movesSent++;
      stats.lastMove = { monitorId: n.mid, normX: n.x, normY: n.y };
      const move = { kind: 'mouseMove', ...stats.lastMove };
      // Native dispatch validates the coordinate and action under the same ownership check.
      if (ipc.isTauri && follow) {
        const sent = await ipc.sendSessionInput(sessionId, move, follow);
        if (press) press.sent = !!sent;
        return;
      }
      const moved = await ipc.sendSessionInput(sessionId, move);
      if (!moved || !follow || !current()) return;
      const sent = await ipc.sendSessionInput(sessionId, follow);
      if (press) press.sent = !!sent;
    }).catch(e => {
      if (!S.ended) console.warn('input', TD.i18n.code(ipc.rawErr(e)) || 'error');
      if (press && generation === S.inputGen) releaseAll();
    });
    if (!press) pendingMotion = entry;
    return request;
  }
  const BTN = ['left', 'middle', 'right', 'x1', 'x2'];
  const BTN_MASK = [[1, 'left'], [2, 'right'], [4, 'middle'], [8, 'x1'], [16, 'x2']];
  function bindPane(p) {
    const cv = p.canvas;
    function syncButtons(e, n) {
      if (!S.buttons.size || typeof e.buttons !== 'number') return false;
      let owned = false;
      for (const press of S.buttons.values()) {
        if (press.pointerId === e.pointerId) { owned = true; break; }
      }
      if (!owned) return false;
      let changed = false, moved = false;
      const flushPos = () => {
        if (moved) return;
        moved = true;
        clearTimeout(S.move.timer); S.move.timer = null;
        if (p.gotFrame) sendMove(n);
        else if (S.move.queued) sendMove(S.move.queued);
      };
      for (const [mask, b] of BTN_MASK) {
        if (e.buttons & mask) continue;
        const press = S.buttons.get(b);
        if (!press || press.pointerId !== e.pointerId) continue;
        changed = true;
        flushPos();
        S.buttons.delete(b);
        queueInput(() => press.sent && ipc.sendSessionInput(sessionId, { kind: 'mouseButton', button: b, pressed: false }))
          .catch(() => releaseAll());
      }
      for (const [mask, b] of BTN_MASK) {
        if (!(e.buttons & mask) || S.buttons.has(b) || !p.gotFrame) continue;
        changed = true;
        moved = true;
        clearTimeout(S.move.timer); S.move.timer = null;
        const press = { pointerId: e.pointerId, sent: false };
        S.buttons.set(b, press);
        sendMove(n, { kind: 'mouseButton', button: b, pressed: true }, press);
      }
      if (changed && !S.buttons.size && cv.hasPointerCapture(e.pointerId)) {
        cv.releasePointerCapture(e.pointerId);
      }
      return changed;
    }
    const onMove = (e) => {
      if (!canInput() || paneDrag || !acceptsDrops() || (e.buttons && !S.buttons.size)) return;
      const n = norm(e, p);
      if (n.inside) picker.point(p.mid, e);
      if (syncButtons(e, n)) return;
      if ((!n.inside || !p.gotFrame) && !S.buttons.size) return;
      const since = performance.now() - S.move.last;
      if (since >= MOVE_INTERVAL_MS) { clearTimeout(S.move.timer); S.move.timer = null; sendMove(n); return; }
      S.move.queued = n;
      if (!S.move.timer) S.move.timer = setTimeout(() => { S.move.timer = null; if (S.move.queued && canInput()) sendMove(S.move.queued); }, Math.ceil(MOVE_INTERVAL_MS - since));
    };
    // Raw updates skip frame alignment. The aligned pointermove that follows repeats the last raw
    // sample, so drop only that echo: chorded buttons arrive as pointermove alone.
    let raw = null;
    if ('onpointerrawupdate' in window) cv.addEventListener('pointerrawupdate', (e) => {
      raw = { id: e.pointerId, buttons: e.buttons, at: e.timeStamp };
      onMove(e);
    });
    cv.addEventListener('pointermove', (e) => {
      if (raw && e.isTrusted && raw.id === e.pointerId && raw.buttons === e.buttons && e.timeStamp <= raw.at) return;
      onMove(e);
    });
    cv.addEventListener('pointerdown', (e) => {
      if (paneDrag || !acceptsDrops()) return;
      if (S.pop) { e.preventDefault(); setPop(null); focusCanvas(); return; }
      if (pendingWinIds || detaching) return;
      // 원격 화면 클릭 = 툴바 · 팝오버 0ms 즉시 수축 (상단에서 클릭했다면 영역을 벗어날 때까지 재개방 안 함)
      if (!TD.dialogOpen()) {
        if (!toolbarTools.pinned()) ovSnapClose();
        OV.inside = OV.block = false;
      }
      setActive(p.mid);
      focusCanvas();
      const n = norm(e, p);
      if (!n.inside || !p.gotFrame) return;
      picker.point(p.mid, e);
      flushHeld(e);
      if (!canInput()) { if (S.info && S.info.viewOnly) TD.toast(t('보기 전용 모드입니다'), 'warn', { key: 'view-only' }); return; }
      const b = BTN[e.button]; if (!b) return;
      e.preventDefault();
      cv.setPointerCapture(e.pointerId);
      clearTimeout(S.move.timer); S.move.timer = null;
      const press = { pointerId: e.pointerId, sent: false };
      S.buttons.set(b, press);
      sendMove(n, { kind: 'mouseButton', button: b, pressed: true }, press);
    });
    cv.addEventListener('pointerup', (e) => {
      const b = BTN[e.button];
      const toRelease = [];
      const primary = b && S.buttons.get(b);
      if (primary && primary.pointerId === e.pointerId) toRelease.push([b, primary]);
      if (typeof e.buttons === 'number') {
        for (const [mask, name] of BTN_MASK) {
          if (name === b || (e.buttons & mask)) continue;
          const press = S.buttons.get(name);
          if (press && press.pointerId === e.pointerId) toRelease.push([name, press]);
        }
      }
      if (!toRelease.length) return;
      if (S.move.queued) { clearTimeout(S.move.timer); S.move.timer = null; sendMove(S.move.queued); }
      for (const [name, press] of toRelease) {
        S.buttons.delete(name);
        queueInput(() => press.sent && ipc.sendSessionInput(sessionId, { kind: 'mouseButton', button: name, pressed: false }))
          .catch(() => releaseAll());
      }
    });
    for (const name of ['pointercancel', 'lostpointercapture']) cv.addEventListener(name, e => {
      if ([...S.buttons.values()].some(press => press.pointerId === e.pointerId)) releaseAll();
    });
    cv.addEventListener('contextmenu', (e) => e.preventDefault());
    cv.addEventListener('wheel', (e) => {
      if (!canInput() || paneDrag || S.pop || !acceptsDrops() || !p.gotFrame) return;
      e.preventDefault();
      const n = norm(e, p);
      if (!n.inside) return;
      const unit = e.deltaMode === 1 ? 40 : e.deltaMode === 2 ? 800 : 1;
      const clamp = (v) => Math.max(-32768, Math.min(32767, Math.round(v)));
      const dy = clamp(-e.deltaY * unit * 1.2), dx = clamp(e.deltaX * unit * 1.2);
      if (dx || dy) {
        flushHeld(e);
        clearTimeout(S.move.timer); S.move.timer = null;
        sendMove(n, { kind: 'mouseWheel', deltaX: dx, deltaY: dy });
      }
    }, { passive: false });
  }

  // Only modifiers participating in current local bindings need deferred delivery.
  const isShift = (code) => code === 'ShiftLeft' || code === 'ShiftRight';
  const K = { held: new Set(), swallow: new Set() };
  const modifiers = new Set(['Shift', 'Control', 'Alt', 'Meta']);
  function resolveCode(e) {
    // Korean IME keys may be reported on the physical right Alt/Ctrl switches.
    if (e.key === 'HangulMode') return 'Lang1';
    if (e.key === 'HanjaMode') return 'Lang2';
    if (TD.scancodes.fromCode(e.code)) return e.code;
    if (modifiers.has(e.key)) return e.key + (e.location === 2 ? 'Right' : 'Left');
    return e.code;
  }
  function sendKey(code, pressed) {
    const k = TD.scancodes.fromCode(code);
    if (k) send({ kind: 'key', scancode: k.scancode, extended: k.extended, pressed, virtualKey: k.virtualKey });
  }
  function modifierDown(e, code) {
    if (isShift(code)) return e.shiftKey;
    if (code.startsWith('Meta')) return e.metaKey;
    return code.startsWith('Control') ? e.ctrlKey : e.altKey;
  }
  function flushHeld(e) {
    if (!canInput() || !activePane()?.gotFrame) { K.held.clear(); return; }
    for (const code of K.held) {
      // Local modifiers stay silent until a remote key confirms they are still down.
      if (!e && K.swallow.has(code)) continue;
      K.held.delete(code);
      if (K.swallow.delete(code) && !modifierDown(e, code)) continue;
      S.pressed.add(code);
      sendKey(code, true);
    }
  }
  function dropHeld() { for (const code of K.held) K.swallow.add(code); K.held.clear(); }
  function localAction(e) {
    const cmd = quick.command(e);
    if (cmd === 'search') return quick.openPalette;
    if (cmd === 'dock') return quick.toggle;
    if (cmd === 'toolbar') return () => toggleToolbar(true);
    if (cmd === 'cycle') return () => cycleMonitor();
    if (cmd?.startsWith('monitor')) {
      const m = mons()[Number(cmd.slice(-1)) - 1];
      return () => { if (m) monitorKey(m.id); };
    }
    return quick.shortcut(e);
  }
  const typingTarget = (el) => el && (el.tagName === 'INPUT' || el.tagName === 'TEXTAREA' || el.isContentEditable);
  const isCanvas = (el) => !!(el && el.classList && el.classList.contains('rc'));
  window.addEventListener('keydown', (e) => {
    if (e.defaultPrevented) { K.swallow.add(resolveCode(e)); return; }
    if (paneDrag || drag || toolbarTools.dragging() || picker.active() || TD.monitorMenu.active()) return;
    if (document.activeElement?.classList.contains('split-sash') && quick.command(e) !== 'toolbar') return;
    if (TD.dialogOpen() || typingTarget(document.activeElement) || S.pop === 'help') return;
    const code = resolveCode(e);
    if (e.repeat && (K.swallow.has(code) || K.held.has(code))) { e.preventDefault(); return; }
    const ae = document.activeElement;
    const onDesktop = isCanvas(ae) || ae === document.body;
    // Navigation and activation keys still belong to the focused local control.
    if (!onDesktop && !e.ctrlKey && !e.altKey && !e.metaKey &&
        (/^(?:Tab|Enter|NumpadEnter|Space|Escape|Arrow\w+|Home|End|PageUp|PageDown)$/.test(code) ||
         ae?.matches('select, [role="combobox"]'))) return;
    const act = localAction(e);
    if (act) {
      e.preventDefault();
      for (const key of K.held) K.swallow.add(key);
      K.swallow.add(code);
      if (e.repeat) return;
      stats.localShortcuts += 1;
      act();
      return;
    }
    if (S.pop || !onDesktop) return;
    if (!canInput() || !activePane()?.gotFrame) return;
    e.preventDefault();
    const asModifier = quick.holdsModifier(code);
    if (asModifier && Array.from(S.pressed).every(isShift) && !S.pressed.has(code)) {
      K.held.add(code);
      return;
    }
    const k = TD.scancodes.fromCode(code);
    if (k || e.key?.length === 1) flushHeld(e);
    if (k) {
      // Some WebView2 / IME paths deliver Shift only as a flag on the next key.
      const temporaryShift = e.shiftKey && !/^(Shift|Control|Alt|Meta)(Left|Right)$/.test(code)
        && !S.pressed.has('ShiftLeft') && !S.pressed.has('ShiftRight');
      if (temporaryShift) sendKey('ShiftLeft', true);
      S.pressed.add(code);
      sendKey(code, true);
      if (temporaryShift) sendKey('ShiftLeft', false);
      // IME toggle keys may never generate a keyup.
      if (k.virtualKey === 0x15 || k.virtualKey === 0x19) { S.pressed.delete(code); sendKey(code, false); }
    } else if (e.key && e.key.length === 1) {
      send({ kind: 'unicodeChar', ch: e.key, pressed: true });
      send({ kind: 'unicodeChar', ch: e.key, pressed: false });
    }
  });
  window.addEventListener('keyup', (e) => {
    let code = resolveCode(e);
    const tracked = key => S.pressed.has(key) || K.held.has(key) || K.swallow.has(key);
    if (modifiers.has(e.key) && !e.location && !tracked(code)) {
      // Release the sole tracked side if the keyup lost its location.
      const other = e.key + (code.endsWith('Right') ? 'Left' : 'Right');
      if (tracked(other)) code = other;
    }
    if (K.swallow.delete(code) && !S.pressed.has(code)) { K.held.delete(code); e.preventDefault(); return; }
    if (K.held.has(code)) {
      // A modifier-only shortcut fires on release, never when it prefixed a remote input.
      const remoteFocused = isCanvas(document.activeElement) || document.activeElement === document.body;
      const alone = [...K.held].every(key => key === code || (!K.swallow.has(key) &&
        key.replace(/(Left|Right)$/, '') !== code.replace(/(Left|Right)$/, '') && modifierDown(e, key)));
      const act = alone && remoteFocused && !S.pop && !S.pressed.size && !S.buttons.size &&
        !TD.dialogOpen() && !picker.active() && !TD.monitorMenu.active() && localAction(e);
      if (act) {
        e.preventDefault();
        K.held.delete(code);
        for (const key of K.held) K.swallow.add(key);
        stats.localShortcuts++;
        act();
        return;
      }
      flushHeld();
    }
    if (!S.pressed.delete(code)) return;
    e.preventDefault();
    sendKey(code, false);
  });
  // 키 고착 방지: 포커스 상실 · 숨김 · 창 닫힘 시 즉시 ReleaseAllKeys
  window.addEventListener('blur', releaseAll);
  document.addEventListener('visibilitychange', () => {
    if (document.hidden) { releaseAll(); return; }
    if (S.ended) return;
    // Frames were left unread while hidden: restart each stream from a keyframe.
    for (const p of panes.values()) {
      recovered(p);
      requestKey(true, p.mid);
      pullFrame(p);
    }
    pingLoop();
  });
  window.addEventListener('pagehide', () => {
    stopTimers();
    if (dprQuery) { dprQuery.removeEventListener('change', onDprChange); dprQuery = null; }
    releaseAll();
    for (const p of panes.values()) if (p.h264) { p.h264.close(); p.h264 = null; }
    if (!ipc.isTauri && TD.mock) TD.mock.unregisterWindow(sessionId);
  });

  /* ---------- 설정 · 언어 (전 창 동기화) ---------- */
  let prefsVersion = 0;
  function adoptPrefs(p, fromEvent = false, revision = clipRevision, clickRead = clickRevision) {
    if (!p) return;
    if (fromEvent) prefsVersion++;
    ipc.applyTheme(p.theme);
    if (p.language && TD.i18n.pref !== p.language) TD.i18n.setPref(p.language);
    if (!writingItems) applyHidden(toolbarItems(TD.toolbarHidden(p)));
    if (typeof p.clipboardAutoSync === 'boolean') {
      if (fromEvent) adoptClipDefault(p.clipboardAutoSync);
      else if (!S.clipBusy && revision === clipRevision) S.clipSync = p.clipboardAutoSync;
    }
    if (typeof p.toolbarClickOnly === 'boolean' && (fromEvent || (!S.clickOnlyBusy && clickRead === clickRevision))) {
      if (fromEvent) ++clickRevision;
      applyClickOnly(p.toolbarClickOnly);
      rememberClickOnly(p.toolbarClickOnly);
    }
    if (typeof p.magneticSnap === 'boolean' && !S.snapBusy) S.snap = p.magneticSnap;
    const al = p.peerAliases && typeof p.peerAliases === 'object' ? p.peerAliases : {};
    const aliasChanged = JSON.stringify(al) !== JSON.stringify(S.aliases);
    S.aliases = al;
    if (aliasChanged && S.info) { renderChip(); setTitle(); renderToolbar(); drawCard(); }
    syncClipBtn(); syncSnapBtn();
    if (S.pop === 'clip') renderClip();
  }
  async function applyPrefs() {
    const revision = clipRevision, clickRead = clickRevision, version = ++prefsVersion;
    try {
      const current = await ipc.getUiPreferences();
      if (version === prefsVersion) adoptPrefs(current, false, revision, clickRead);
    } catch { /* Keep the last known settings if this read fails. */ }
  }
  function relabel() {
    quick.relabel();
    renderToolbar(); renderChip(); renderPanes(); setTitle(); drawCard();
    if (S.pop === 'help') renderHelp();
    if (S.pop === 'custom') renderCustom();
    fileManager.relabel();
    syncSnapBtn(); syncFullscreen(); renderVddBtns(); toolbarTools.refresh();
    labelShield(); renderShield();
  }
  TD.i18n.onChange(relabel);

  /* ---------- 시작 ---------- */
  let pinging = false;
  async function pingLoop() {
    if (S.ended || !S.info || pinging || document.hidden) return;
    pinging = true;
    try {
      const p = await ipc.pingPeer(S.info.peerIp);
      if (S.ended) return;
      S.path = p.connectionKind;
      S.latency = p.latencyMs;
    } catch (e) {
      if (!S.ended) S.path = 'unknown';
    } finally {
      pinging = false;
    }
    if (!S.ended) renderChip();
  }
  function adopt(info) {
    S.info = info;
    if (Array.isArray(info.openMonitorIds)) S.openIds = info.openMonitorIds.slice();
    const mine = Array.isArray(info.windowMonitors) && info.windowMonitors.length ? info.windowMonitors
      : [S.activeMid != null && mons().some((m) => m.id === S.activeMid) ? S.activeMid : info.activeMonitorId].filter((x) => x != null);
    if (S.activeMid == null || !mine.includes(S.activeMid)) S.activeMid = mine.includes(info.activeMonitorId) ? info.activeMonitorId : mine[0];
    layoutPanes(splitOrder(mine));
    S.openIds = Array.from(new Set(S.openIds.concat(S.winIds)));
  }
  // Coalesce events during a read or mutation. Only the newest generation can commit.
  async function refreshWindowSet() {
    if (S.ended) return;
    const gen = ++winGen;
    if (refreshing || pendingWinIds || detaching) { refreshPending = true; return; }
    refreshing = true;
    refreshPending = false;
    try {
      const info = await ipc.getSessionInfo(sessionId, null);
      if (gen !== winGen || S.ended) return;
      if (!info || info.state === 'disconnected') { ended(lostSpec); return; }
      if (info.state === 'reconnecting') { onSessionState(info); return; }
      if (S.reconnecting && info.state === 'connected') S.epoch = 0;
      if (Number.isFinite(info.epoch) && info.epoch < S.epoch) {
        if (awaitingSnapshot || recoverySelection) {
          if (++snapshotFailures < 3) refreshPending = true;
          else ended(lostSpec);
        }
        return;
      }
      // A desktop, permission or session event can precede the last listener.
      // Apply the complete per-window snapshot before enabling input.
      snapshotFailures = 0;
      const controlLost = !S.info.viewOnly && info.viewOnly;
      S.info = Object.assign({}, S.info, info, { activeMonitorId: S.activeMid });
      if (controlLost) releaseAll();
      if (Array.isArray(info.openMonitorIds)) S.openIds = info.openMonitorIds.slice();
      const mine = Array.isArray(info.windowMonitors) ? info.windowMonitors : [];
      const ordered = splitOrder(mine);
      const recovering = !!recoverySelection;
      if (recovering && ordered.length) {
        const [restored] = TD.layout.restore(mons(), recoverySelection);
        S.activeMid = ordered.includes(restored) ? restored : ordered[0];
      }
      recoverySelection = null;
      awaitingSnapshot = false;
      if (ordered.length && (recovering || ordered.length !== S.winIds.length || ordered.some((id, i) => id !== S.winIds[i]))) {
        layoutPanes(ordered);
        rememberLayout();
      } else if (!mons().length && S.winIds.length) layoutPanes([]);
      S.info.activeMonitorId = S.activeMid;
      setDisplay(info.displayState || (mons().length ? 'ready' : 'waitingDisplay'), { uipi: !!info.uipiBlocked, epoch: info.epoch, controllable: info.controllable });
      syncShield(info);
      applyMode(); renderPanes(); renderToolbar(); renderChip(); setTitle();
      if (S.reconnecting) onSessionState(info);
    } catch (e) {
      if (gen === winGen && !S.ended && (awaitingSnapshot || recoverySelection)) {
        if (++snapshotFailures < 3) refreshPending = true;
        else ended(lostSpec);
      }
    }
    finally {
      refreshing = false;
      if (refreshPending && !pendingWinIds && !detaching) refreshWindowSet();
    }
  }
  // Another viewer may have replaced a tile in this window. The event can
  // arrive before or after the native ownership update.
  window.addEventListener('storage', event => {
    if (event.key === TD.layout.ORDER_KEY && S.info && !S.ended && !S.reconnecting) refreshWindowSet();
  });
  async function start() {
    stage.classList.add('waiting');
    waitCard();
    await ipc.listen(ipc.EVENTS.clipboardSyncChanged, (ev) => {
      if (ev && ev.sessionId === sessionId) receiveClipSync(ev.enabled);
    });
    try { applyClickOnly(localStorage.getItem(CLICK_KEY) === 'true'); } catch (e) { /* Keep the default. */ }
    await ipc.listen(ipc.EVENTS.uiPreferencesChanged, (p) => adoptPrefs(p, true));
    await applyPrefs();
    window.addEventListener('focus', () => {
      applyPrefs();
    });
    if (!sessionId) { ended(() => ({ title: t('세션 정보가 없습니다'), actions: [closeBtn] })); return; }
    let info = null;
    try { info = await ipc.getSessionInfo(sessionId, S.activeMid); }
    catch (e) {
      // Ownership can change after the native window URL was created.
      try { info = await ipc.getSessionInfo(sessionId, null); } catch (_) { info = null; }
    }
    if (!info || info.state === 'disconnected') { ended(() => ({ title: t('세션을 찾을 수 없습니다'), actions: [closeBtn] })); return; }
    adopt(info);
    TD.layout.showNotice(info.peerId, sessionId);
    toolbarTools.connect(info.peerId);
    quick.connect(info.peerId).catch(() => TD.toast(t('빠른 액션을 불러오지 못했습니다'), 'err'));
    drawCard();
    setDisplay(info.displayState || (mons().length ? 'ready' : 'waitingDisplay'), { uipi: !!info.uipiBlocked, epoch: info.epoch, controllable: info.controllable });
    syncShield(info);
    setTitle();
    syncFullscreen(!!document.fullscreenElement);
    ipc.win.isFullscreen().then(syncFullscreen).catch(() => {});
    applyMode(); renderChip(); renderToolbar();
    if (info.state === 'reconnecting') onSessionState(info);
    await ipc.listen(ipc.EVENTS.frameReady, (p) => {
      if (!p || p.sessionId !== sessionId) return;
      const pane = p.monitorId != null ? panes.get(p.monitorId) : activePane();
      if (!pane) return;
      stats.eventPulls += 1;
      pullFrame(pane);
    });
    await ipc.listen(ipc.EVENTS.sessionState, (next) => {
      if (!next || next.sessionId !== sessionId) return;
      // 이 창의 모니터는 이 창이 정함(다른 창의 선택으로 덮어쓰지 않음) · 목록 자체의 변화(추가 · 제거 · 0개)는 즉시 반영
      // The restored connection starts its own display epoch sequence.
      if (S.reconnecting && next.state === 'connected') S.epoch = 0;
      if (Number.isFinite(next.epoch) && next.epoch < S.epoch) return;
      const before = JSON.stringify(mons().map((m) => m.id));
      const connected = next.state === 'connected';
      const monitors = Array.isArray(next.monitors) && (next.monitors.length || (connected && next.displayState === 'waitingDisplay')) ? next.monitors : S.info.monitors;
      S.info = Object.assign({}, S.info, next, { activeMonitorId: S.activeMid, monitors });
      if (Array.isArray(next.openMonitorIds)) S.openIds = Array.from(new Set(next.openMonitorIds.concat(S.winIds)));
      if (JSON.stringify(mons().map((m) => m.id)) !== before) {
        if (S.winIds.some((x) => !monById(x))) layoutPanes(S.winIds.filter((x) => monById(x)));
        refreshWindowSet();
      } else if (refreshing || pendingWinIds || detaching || (connected && Array.isArray(next.windowMonitors) && next.windowMonitors.length)) refreshWindowSet();
      if (connected && next.displayState) setDisplay(next.displayState, {
        uipi: typeof next.uipiBlocked === 'boolean' ? next.uipiBlocked : undefined,
        epoch: Number.isFinite(next.epoch) ? next.epoch : undefined,
        controllable: typeof next.controllable === 'boolean' ? next.controllable : undefined,
      });
      if (connected) syncShield(next);
      applyMode(); renderPanes(); renderToolbar(); renderChip(); setTitle();
      if (!S.ended) onSessionState(next);
    });
    // v1.1: 해상도 결과 · 호스트 화면 가리기 · 호스트의 화면 공유 일시 중지
    await ipc.listen(ipc.EVENTS.displayModeChanged, onModeEvent);
    await ipc.listen(ipc.EVENTS.hostCurtainChanged, (c) => {
      if (!c || c.sessionId !== sessionId || S.ended) return;
      adoptCurtain({ active: c.active === true, allowed: c.allowed === true, reason: typeof c.reason === 'string' ? c.reason : null }, 'event');
    });
    await ipc.listen(ipc.EVENTS.hostPrivacyChanged, (p) => {
      if (!p || p.sessionId !== sessionId || S.ended) return;
      setPrivacy(p.paused === true, Number.isFinite(p.epoch) ? p.epoch : undefined);
    });
    await ipc.listen(ipc.EVENTS.desktopState, (d) => {
      if (!d || d.sessionId !== sessionId || S.ended || S.reconnecting || (Number.isFinite(d.epoch) && d.epoch < S.epoch)) return;
      if (S.info && d.desktop) S.info.activeDesktop = d.desktop;
      setDisplay(d.displayState, { controllable: d.controllable, uipi: !!d.uipiBlocked, epoch: Number.isFinite(d.epoch) ? d.epoch : undefined });
      if (d.displayState === 'ready' && !mons().length) refreshInfo(false);
      else if (d.displayState === 'ready' && !S.winIds.length) refreshWindowSet();
    });
    await ipc.listen(ipc.EVENTS.activeMonitors, (p) => {
      if (!p || p.sessionId !== sessionId || !Array.isArray(p.monitorIds)) return;
      S.openIds = p.monitorIds.slice();
      if (p.cause === 'removed' && S.winIds.some((x) => !S.openIds.includes(x))) TD.toast(t('이 모니터가 원격 PC에서 분리되었습니다'), 'warn', { key: 'mon-removed' });
      renderSeg();
      if (!detaching && !pendingWinIds && S.winIds.every(id => S.openIds.includes(id))) rememberLayout();
      refreshWindowSet();
    });
    let lastTransferSeq = -1;
    let lastPing = -Infinity;
    const clipButton = $('#b-clip');
    await ipc.listen(ipc.EVENTS.clipboardTransferred, (c) => {
      if (!c || c.sessionId !== sessionId) return;
      if (c.transferSeq != null) {
        if (c.transferSeq <= lastTransferSeq) return;
        lastTransferSeq = c.transferSeq;
      }
      S.clipLast = Object.assign({}, c, { at: Date.now() });
      const now = performance.now();
      if (now - lastPing >= 1500) {
        lastPing = now;
        clipButton.classList.add('ping');
        setTimeout(() => clipButton.classList.remove('ping'), 700);
      }
      if (S.pop === 'clip') renderClip();
    });
    await ipc.listen(ipc.EVENTS.fileProgress, fileManager.progress);
    await ipc.listen(ipc.EVENTS.fileTransferUpdated, fileManager.progress);
    await ipc.listen(ipc.EVENTS.serviceAlert, (a) => { if (a && a.message) TD.toast(ipc.errText(a.message), a.level === 'error' ? 'err' : 'warn'); });
    pingLoop(); if (!S.ended) pingTimer = setInterval(pingLoop, 5000);
    fileManager.sync();
    // The initial read and event registration are not atomic.
    await refreshWindowSet();
    if (S.ended) return;
    if (!refreshing && !refreshPending && !pendingWinIds && !detaching) rememberLayout();
    // A saved pin or an explicit user action is the only reason to start expanded.
    focusCanvas();
    for (const p of panes.values()) pullFrame(p);
    watchdogTimer = setTimeout(frameWatchdog, 250);
  }
  /* QA 진단용 읽기 전용 상태 */
  TD.viewerState = () => ({ winIds: S.winIds.slice(), activeMid: S.activeMid, openIds: S.openIds.slice(), reconnecting: S.reconnecting, ended: S.ended, hidden: S.hidden.slice(), clipSync: S.clipSync, clickOnly: S.clickOnly, files: fileManager.size(), fps: fpsNow(), display: S.display, uipi: S.uipi, snap: S.snap, canInput: !!canInput(), title: S.info ? peerTitle() : '', monitors: mons().map((m) => m.id), manual: fileManager.manual() });
  const baseState = TD.viewerState;
  TD.viewerState = () => Object.assign(baseState(), {
    privacyPaused: S.privacyPaused, pop: S.pop,
    curtain: { active: S.curtain.active, allowed: S.curtain.allowed, reason: S.curtain.reason, busy: S.curtain.busy },
    displayMode: {
      monitorId: R.mid, loading: R.loading, error: R.error, busy: R.busy,
      current: R.data ? R.data.current : null, original: R.data ? R.data.original : null, modes: R.data ? R.data.modes.slice() : [],
      hasOriginal: Object.fromEntries(R.hasOriginal),
      pending: R.pending ? { requestId: R.pending.requestId, monitorId: R.pending.mid, secs: R.pending.secs, left: Math.max(0, Math.ceil((R.pending.deadline - performance.now()) / 1000)) } : null,
    },
  });
  /* 내 화면에 맞추기의 순수 계산 (QA · 테스트용 공개) */
  TD.viewerDisplay = { pick: pickMode, target: matchTarget, unique: uniqueModes, text: modeText };
  start();
})();

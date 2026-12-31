/* Remote viewer with event-driven frame reads and per-pane input routing.
 * #b-file opens the local file manager. #b-snap controls magnetic snapping.
 *             tailnet://desktop-state → UAC 보류(desktopHeld: 연결 유지 · 픽셀 지움 · 입력 차단) / 0모니터(waitingDisplay: 가상 모니터 추가) ·
 *             uipiBlocked 안내 · 세션의 모니터 목록 변화 즉시 반영 · 원격 VDD 추가/제거 · PC 별칭 제목
 * · 연결 대기 카드: 200ms 뒤 등장(--mat-sheet) · 5s wake / retry · [연결 끊기] 항상
 * · 상단 1줄 프로스트 글래스 툴바 = 화면 · 모니터 · 제어 전부 (이탈 350ms 즉각 수축, 캔버스 클릭 0ms)
 * v0.3
 * · #7 스플릿: .stage > .panes.n1~n4 > .pane[data-mon] — 패널마다 캔버스 · 디코더 · 맞춤/1:1 · norm(e, pane) 가 정확한 monitorId 전송
 *   창의 모니터 집합은 set_window_monitors 로 창을 부수지 않고 바꿈 (§10.5 · 창 레이블 viewer-<sid>-w<n>)
 * · Keep windows during reconnect. Offer sign-in or close on termination.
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
    { value: 'auto', label: '자동', fps: 60, tip: '연결 지연에 맞춰 자동 조절 · 최대 60fps' },
  ];
  const PEER_QUALITY = 'td.peerQuality';
  const PEER_EDGE_SNAP = 'td.suppressEdgeSnap';
  const qualityOption = value => QUALITY.find(option => option.value === value);
  const qualityPeer = () => typeof S.info?.peerId === 'string' && S.info.peerId.trim() ? S.info.peerId : null;
  let qualityQueue = Promise.resolve();
  function qualityStorageError() {
    TD.toast(t('이 PC의 화질 설정을 저장할 수 없습니다. 로컬 저장소를 확인하세요.'), 'err', { key: PEER_QUALITY });
  }
  function savedQuality(peer, checkAccess = false) {
    if (!peer) return undefined;
    try {
      if (checkAccess) localStorage.getItem(PEER_QUALITY);
      return qualityOption(TD.peerSetting(PEER_QUALITY, peer))?.value;
    } catch {
      if (checkAccess) qualityStorageError();
      return undefined;
    }
  }
  function renderQualitySwitch() {
    if (S.pop !== 'q') return;
    const peer = qualityPeer(), sw = $('#remember-peer-quality');
    const remembered = savedQuality(peer) !== undefined;
    $('#remember-quality-label').textContent = t('이 PC의 화질 기억');
    sw.setAttribute('aria-checked', String(remembered));
    sw.disabled = !peer || S.ended || (!remembered && !qualityOption(S.info.quality));
  }
  function saveQuality(peer, value) {
    if (!peer || peer !== qualityPeer() || (value !== undefined && !qualityOption(value))) return;
    // The shared helper absorbs storage errors. Verify both writes and removals.
    try {
      localStorage.getItem(PEER_QUALITY);
      TD.savePeerSetting(PEER_QUALITY, peer, value);
      if (TD.peerSetting(PEER_QUALITY, peer) !== value) throw new Error('Quality preference unavailable');
    } catch {
      qualityStorageError();
    }
    renderQualitySwitch();
  }
  $('#remember-peer-quality').addEventListener('click', e => {
    const peer = qualityPeer(), sw = e.currentTarget;
    if (!peer || sw.disabled || S.ended || S.pop !== 'q') return;
    saveQuality(peer, sw.getAttribute('aria-checked') === 'true' ? undefined : S.info.quality);
  });
  window.addEventListener('storage', e => {
    if (e.key === null || e.key === PEER_QUALITY) renderQualitySwitch();
    if (e.key === null || e.key === PEER_EDGE_SNAP) loadEdgeSnapSetting();
  });
  $('#pop').addEventListener('keydown', e => {
    if (S.pop !== 'q' || e.altKey || e.ctrlKey || e.metaKey || e.shiftKey) return;
    const step = { ArrowRight: 1, ArrowDown: 1, ArrowLeft: -1, ArrowUp: -1 }[e.key];
    if (!step) return;
    const items = Array.from(pop.querySelectorAll('button:not(:disabled)')).filter(b => b.offsetParent !== null && !b.closest('[hidden]'));
    const index = items.indexOf(document.activeElement);
    if (index < 0) return;
    e.preventDefault();
    items[(index + step + items.length) % items.length].focus();
  });
  const HEVC_RETRY = 'HEVC 디코딩 오류로 H.264로 전환했습니다. 다시 시도하려면 HEVC 또는 자동을 선택하세요.';
  const H264_REFUSED = '영상을 H.264로 전환하지 못했습니다 · 화면이 멈춰 있으면 다시 시도하세요';
  // videoHevc가 없는 이유: 이 PC(뷰어)의 디코더인지, 호스트가 제공하지 않은 것인지
  const HEVC_NO_DECODER = '이 PC에서 HEVC 하드웨어 디코딩을 사용할 수 없어 H.264로 동작합니다';
  const HEVC_NOT_OFFERED = "상대 PC가 이 연결에 HEVC를 제공하지 않아 H.264로 동작합니다. 상대 PC의 설정에서 'HEVC 하드웨어 인코딩 허용'을 확인한 후 다시 연결하세요.";
  const HEVC_WAITING = '이 모니터의 마지막 화면은 H.264로 받았습니다. 화면이 바뀌고 상대 PC가 HEVC를 보낼 수 있으면 자동으로 바뀝니다.';
  let hevcDecoder = null; // null = 아직 모름
  function checkHevcDecoder() {
    if (hevcDecoder !== null || typeof ipc.detectHevc !== 'function') return;
    ipc.detectHevc().then((ok) => {
      if (hevcDecoder === ok) return;
      hevcDecoder = ok;
      if (S.pop === 'q') renderPop();
    });
  }
  const CODEC_PREFS = [
    { value: 'auto', label: '자동', tip: '지원 시 HEVC, 아니면 H.264 자동 선택' },
    { value: 'hevc', label: 'HEVC', tip: '고효율 하드웨어 코덱 (H.265)' },
    { value: 'h264', label: 'H.264', tip: '호환성 우선 하드웨어 코덱' },
  ];
  /* #12 숨길 수 있는 툴바 항목 (상태 칩 · 모니터 · 편집 · 끊기는 항상 고정) */
  const ITEMS = [
    ['split', '#b-split', 'split', '분할 보기'], ['popout', '#b-pop', 'popout', '새 창으로 분리'], ['move', '#b-move', 'window', '창 옮기기'],
    ['quality', '#b-q', 'quality', '화질'], ['displayMode', '#b-res', 'resolution', '원격 해상도'], ['scale', '#b-scale', 'scale-fit', '배율'],
    ['loupe', '#b-loupe', 'search', '4K 확대 렌즈'], ['pointerPing', '#b-ping', 'sparkle', '포인터 표시'], ['clipboard', '#b-clip', 'clipboard', '클립보드'],
    ['file', '#b-file', 'folder', '파일 관리'], ['actions', '#b-actions', 'drawer', '빠른 액션'], ['magnet', '#b-snap', 'magnet', '자석 모드'],
    ['viewOnly', '#b-mode', 'eye', '보기 전용'], ['hostCurtain', '#b-curtain', 'eye-off', '상대 모니터 가리기'], ['fullscreen', '#b-full', 'fullscreen', '전체화면'],
    ['keyframe', '#b-key', 'keyframe', '화면 새로고침'], ['sas', '#b-sas', 'shield', 'Ctrl+Alt+Del'],
  ];
  const POPS = { split: ['#b-split', '#split-pop'], popout: ['#b-pop', '#popout-pop'], vdd: ['#b-vadd', '#vdd-pop'], q: ['#b-q', '#pop'], res: ['#b-res', '#res-pop'], help: [null, '#hpop'], clip: ['#b-clip', '#clpop'], custom: ['#b-custom', '#cpop'] };
  const MOVE_INTERVAL_MS = 8; // ~120Hz 마우스 이동 스로틀
  const RETRACT_MS = 350; // 영역 이탈 → 수축 시작 (페이드 140ms 포함 총 ≤ 490ms)
  const IDLE_MS = 1200; // 새 프레임이 없으면 "대기"
  const HOST_CURSOR_STALL_MS = 2000; // 호스트 커서 베이킹 중 2초 이상 프레임이 끊기면 fail-open 복원
  const REMOTE_CURSOR_SHAPES = new Set([
    'default', 'text', 'pointer', 'ewResize', 'nsResize', 'nwseResize', 'neswResize',
    'move', 'wait', 'progress', 'notAllowed', 'crosshair', 'help',
  ]);
  const FT_N = 64; // FPS 링 버퍼
  const RECONNECT_KEY = 'td.reconnect';
  // Poll recovery. A failing stream ends only after FAIL_LIMIT_MS without one good reply.
  const FAIL_LIMIT_MS = 10000, RETRY_MIN_MS = 50, RETRY_MAX_MS = 1000, POLL_TIMEOUT_MS = 4000;
  const WATCHDOG_FAST_MS = 250, WATCHDOG_IDLE_MS = 1000;
  const BACKUP_PULL_FAST_MS = 200, BACKUP_PULL_IDLE_MS = 2500;
  const FOCUS_PREFS_COOLDOWN_MS = 15000;
  const CLOSE_FAILED_MS = 10000, IPC_RELOAD_KEY = 'td.ipcFallbackReload';
  const MAX_SAFE_BIGINT = BigInt(Number.MAX_SAFE_INTEGER);
  function seqNum(v) {
    if (typeof v === 'bigint') return v >= 0n && v <= MAX_SAFE_BIGINT ? Number(v) : null;
    return Number.isSafeInteger(v) && v >= 0 ? v : null;
  }
  const S = {
    info: null, winIds: [], activeMid: midParam != null && /^\d+$/.test(midParam) ? Number(midParam) : null, openIds: [],
    scale: 'fit', fullscreen: false, ended: false, reconnecting: false, gotFrame: false,
    ft: new Float64Array(FT_N), fti: 0, lastFrameAt: 0,
    inputGen: 0, pressed: new Set(), buttons: new Map(), staleButtons: false, pop: null,
    move: { last: 0, timer: null, queued: null },
    hidden: TD.DEFAULT_HIDDEN, clipSync: false, clipBusy: false, clipFilePath: false, clipFilePathBusy: false, clipLast: null, cardSpec: null, keyAsked: new Map(),
    clickOnly: false, clickOnlyBusy: false,
    barCollapsed: false, barBusy: false,
    suppressEdgeSnap: false,
    // v0.4
    desktop: null, frameGen: 0, controllable: true,
    ipcFallback: false,
    display: 'ready', uipi: false, epoch: 0, aliases: {}, snap: true, snapBusy: false, vddBusy: false, vddPreset: '1080p',
    // v1.1: 호스트가 화면 공유를 멈춤(privacyPaused) · 호스트 화면 가리기(curtain: 호스트가 알려 준 상태만 믿음)
    privacyPaused: false, privacyEpoch: null,
    curtain: { active: false, allowed: false, reason: null, busy: false },
    // v1.2: 활성 비디오 코덱('HEVC' | 'H.264' | null) · 코덱 선택('auto' | 'hevc' | 'h264') · 세션 단위 HEVC 폴백 잠금
    activeCodec: null, codecPref: 'auto', hevcFallbackLocked: false, codecFallbackFailed: false,
    // v1.3: 4K 확대 렌즈 · 스플릿 0ms Zen Focus · 3초 고스트 포인터
    loupePrefs: TD.loupe ? { ...TD.loupe.DEFAULTS } : { shape: 'square', size: 'md', zoom: 2.0 },
    prefsSnapshot: null, zenMid: null, pingMode: false,
  };
  /* v1.1 원격 해상도: data = 마지막으로 받은 모드 목록(mid 별 1개) · pending = 유지/되돌리기를 기다리는 변경(이 창이 요청한 것만)
   * seen/queue = 커맨드 응답과 같은 내용의 이벤트를 한 번만 처리하기 위한 서명 · 대기열 */
  const R = { mid: null, data: null, loading: false, error: '', token: 0, busy: false, pending: null, lapsed: null, timer: 0, grace: 0, lastRequest: new Map(), hasOriginal: new Map(), seen: [], queue: [] };
  /* §11.4 별칭 우선 제목 (원래 이름은 툴팁) */
  const peerTitle = () => { if (!S.info) return ''; const a = S.aliases[S.info.peerId]; return TD.safeDisplay(typeof a === 'string' && a.trim() ? a.trim() : S.info.peerName); };
  // QA/진단용 읽기 전용 카운터
  const stats = { eventPulls: 0, backupPulls: 0, movesMerged: 0, wheelsMerged: 0, framesDrawn: 0, movesSent: 0, movesRejected: 0, lastRetractMs: null, localShortcuts: 0, lastMove: null };
  TD.viewerStats = stats;

  /* ---------- 상태 카드: 대기(200ms 뒤 등장) · 재연결 · 종료 · 오류 — spec 함수로 그려 언어를 바꾸면 다시 그림 ---------- */
  const RECONNECT_POLL_MS = 1000;
  let waitTimer = 0, clipAgoTimer = 0, chipTimer = 0, watchdogTimer = 0, watchdogDelay = WATCHDOG_FAST_MS, reconnectWatchTimer = 0, loupeSaveTimer = 0, pingRingTimer = 0;
  function stopReconnectWatch() {
    if (reconnectWatchTimer) { clearInterval(reconnectWatchTimer); reconnectWatchTimer = 0; }
  }
  function startReconnectWatch() {
    if (reconnectWatchTimer || S.ended) return;
    reconnectWatchTimer = setInterval(() => {
      if (S.ended || !S.reconnecting) { stopReconnectWatch(); return; }
      // Another read would discard the one still on its way, so a slow answer would never count.
      if (!refreshing) refreshWindowSet();
    }, RECONNECT_POLL_MS);
  }
  function stopTimers() {
    clearTimeout(waitTimer); waitTimer = 0;
    clearInterval(clipAgoTimer); clipAgoTimer = 0;
    clearInterval(chipTimer); chipTimer = 0;
    clearMetrics();
    clearTimeout(watchdogTimer); watchdogTimer = 0;
    clearTimeout(loupeSaveTimer); loupeSaveTimer = 0; loupeChosen = {};
    clearTimeout(pingRingTimer); pingRingTimer = 0;
    stopReconnectWatch();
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
    el.className = 'vcard' + (o.spin ? ' wait' : '') + (o.cls ? ' ' + o.cls : '') + (S.ended || S.reconnecting ? ' front' : '');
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
    scheduleTags();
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
      const saved = newestPrefs(await ipc.setToolbarClickOnly(next));
      if (revision === clickRevision) {
        const value = saved?.toolbarClickOnly ?? next;
        applyClickOnly(value);
        rememberClickOnly(value);
      }
    } catch (e) {
      if (revision === clickRevision) applyClickOnly(S.prefsSnapshot?.toolbarClickOnly ?? previous);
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
  // The folded handle is invisible until the pointer is near it, so the first few
  // connections show where the toolbar lives before it folds.
  const INTRO_KEY = 'td.toolbarIntro', INTRO_TIMES = 3, INTRO_MS = 5000;
  let introduced = false;
  function introduceToolbar() {
    if (introduced) return;
    introduced = true;
    if (S.clickOnly || toolbarTools.pinned() || OV.open || TD.dialogOpen()) return;
    try {
      const seen = Number(localStorage.getItem(INTRO_KEY)) || 0;
      if (seen >= INTRO_TIMES) return;
      localStorage.setItem(INTRO_KEY, String(seen + 1));
    } catch (e) { return; } // Without the count it would open every time.
    ovEnter();
    // Any later enter or leave replaces this timer, and ovTry keeps a toolbar in use open.
    OV.t = setTimeout(ovTry, INTRO_MS);
    const key = toolbarTools.key();
    TD.toast(key ? t('툴바는 화면 가장자리의 손잡이나 {key}로 다시 열 수 있습니다', { key }) : t('툴바는 화면 가장자리의 손잡이로 다시 열 수 있습니다'),
      'info', { key: 'toolbar-intro', ms: INTRO_MS });
  }
  function ovSnapClose() { clearTimeout(OV.t); OV.t = null; OV.leaveAt = 0; if (OV.open) setOv(false, true); }
  function toggleToolbar(keyboard) {
    if (OV.open) { OV.block = true; setOv(false); return; }
    OV.kb = keyboard;
    ovEnter();
    // Start at the monitor that is shown. With a single monitor there is nothing to switch.
    if (keyboard) (tb.querySelector('#mseg:not([hidden]) button:is([aria-checked="true"], .cur):enabled')
      || tb.querySelector('.ib:not([hidden]):not(#b-collapse)'))?.focus();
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
    if (kind) loupeCtrl?.hide();
    const previous = S.pop;
    S.pop = kind;
    for (const [k, [btn, box]] of Object.entries(POPS)) {
      if (btn) $(btn).setAttribute('aria-expanded', String(kind === k));
      $(box).hidden = kind !== k;
    }
    if (previous === 'help' && kind !== 'help') shortcutEditor.closed();
    if (previous === 'clip' && kind !== 'clip') forgetCopiedFiles();
    if (!kind) { toolbarTools.refresh(); ovRecheck(); return; }
    if (kind === 'q') renderPop();
    else if (kind === 'help') shortcutEditor.open();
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
    if (byUser && S.pop) setPop(null);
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
  function renderPop() {
    const i = S.info; if (!i || S.pop !== 'q') return;
    const focused = pop.contains(document.activeElement) ? document.activeElement.dataset.v : null;
    $('#pop-lbl').textContent = t('화질');
    renderQualitySwitch();
    renderEffectiveQuality();
    pop.setAttribute('aria-label', t('화질 / FPS'));
    $('#pop-opts').replaceChildren(...QUALITY.map((q) => h('button', { type: 'button', text: t(q.label), data: { v: q.value }, attrs: { role: 'menuitemradio', 'aria-checked': String(q.value === i.quality), 'data-tip': t(q.tip), 'data-tip-pos': 'bottom' }, on: { click: () => setQuality(q.value) } })));
    const codecLbl = $('#pop-codec-lbl'), codecOpts = $('#pop-codec-opts');
    if (codecLbl && codecOpts) {
      codecLbl.textContent = t('코덱');
      const hevcCap = hasCap('videoHevc');
      const selectedCodec = !hevcCap ? 'auto' : S.hevcFallbackLocked ? 'h264' : S.codecPref;
      if (!hevcCap) checkHevcDecoder();
      const waiting = hevcCap && S.codecPref !== 'h264' && S.activeCodec === 'H.264';
      const codecTip = !hevcCap
        ? t(hevcDecoder === null ? '이 세션은 HEVC를 지원하지 않아 자동(H.264)으로 동작합니다' : hevcDecoder ? HEVC_NOT_OFFERED : HEVC_NO_DECODER)
        : S.hevcFallbackLocked ? t(S.codecFallbackFailed ? H264_REFUSED : HEVC_RETRY) : null;
      codecOpts.replaceChildren(...CODEC_PREFS.map((c) => h('button', {
        type: 'button',
        text: c.value === 'auto' ? t(c.label) : c.label,
        disabled: !hevcCap,
        data: { v: 'codec:' + c.value, codec: c.value },
        attrs: {
          role: 'menuitemradio',
          'aria-checked': String(c.value === selectedCodec),
          'data-tip': codecTip || t(waiting && c.value !== 'h264' ? HEVC_WAITING : c.tip),
          'data-tip-pos': 'bottom',
        },
        on: { click: () => setVideoCodec(c.value) },
      })));
    }
    renderPaneCodecs();
    if (focused) { const el = Array.from(pop.querySelectorAll('button:not(:disabled)')).find((b) => b.dataset.v === focused); if (el) el.focus(); }
  }
  /* Each monitor has an encoder of its own, so one can be in HEVC while the next is in H.264. Null = no picture yet. */
  const paneCodec = (p) => (!p?.gotFrame ? null : p.activeCodec || (p.video ? null : 'tiles'));
  function renderPaneCodecs() {
    if (S.pop !== 'q') return;
    const box = $('#pop-mons'), list = S.winIds.map((id) => [monById(id), paneCodec(panes.get(id))]).filter(([m]) => m);
    const known = list.map(([, codec]) => codec).filter(Boolean);
    const differ = known.includes('HEVC') && known.some((codec) => codec !== 'HEVC');
    box.hidden = list.length < 2;
    box.setAttribute('aria-label', t('모니터별 코덱'));
    box.replaceChildren(...(box.hidden ? [] : [
      ...list.map(([m, codec]) => h('div', { class: 'pop-mon', data: { mid: m.id } }, [
        h('span', { text: monName(m) }),
        h('span', { class: 'mono', text: codec === 'tiles' ? t('타일 (코덱 없음)') : codec || t('확인 중') }),
      ])),
      differ && h('p', { class: 'pop-mons-why', text: t('모니터마다 다를 수 있습니다 · 화면이 바뀌지 않고 있거나, 그 모니터의 그래픽 카드가 HEVC로 인코딩하지 못할 수 있습니다') }),
    ].filter(Boolean)));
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
          const saved = newestPrefs(await ipc.updateViewerToolbar(stored));
          previous = saved?.hiddenToolbarItems ? toolbarItems(saved.hiddenToolbarItems) : target;
          if (!pendingItems) applyHidden(previous);
        } catch (e) {
          if (pendingItems) continue;
          applyHidden(S.prefsSnapshot ? toolbarItems(TD.toolbarHidden(S.prefsSnapshot)) : previous);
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
  function syncBarSwitch() {
    const button = $('#custom-monitor-bar', cpop);
    if (!button) return;
    button.setAttribute('aria-checked', String(S.barCollapsed));
    button.setAttribute('aria-disabled', String(S.barBusy));
    button.setAttribute('aria-busy', String(S.barBusy));
  }
  function applyBarSetting(collapsed) {
    if (S.barCollapsed === collapsed) return;
    TD.monitorMenu.close();
    cancelPaneDrag();
    S.barCollapsed = collapsed;
    expandedBar = null;
    for (const p of panes.values()) syncPaneBar(p);
    scheduleTags();
    syncBarSwitch();
  }
  async function setBarCollapsed(next) {
    if (S.barBusy) return;
    const previous = S.barCollapsed;
    S.barBusy = true;
    applyBarSetting(next);
    try {
      const saved = newestPrefs(await ipc.setMonitorBarCollapsed(next));
      applyBarSetting(saved?.monitorBarCollapsed ?? next);
    } catch (e) {
      applyBarSetting(S.prefsSnapshot?.monitorBarCollapsed ?? previous);
      TD.toast(t('모니터 바 설정을 저장하지 못했습니다') + ' · ' + ipc.errText(e), 'err', { key: 'monitor-bar' });
    } finally {
      S.barBusy = false;
      syncBarSwitch();
    }
  }
  function syncEdgeSnapSwitch() {
    const toggle = $('#custom-edge-snap', cpop);
    toggle.closest('.cp-edge-snap').hidden = !hasCap('suppressEdgeSnap');
    toggle.disabled = !S.info?.peerId || S.ended;
    toggle.setAttribute('aria-checked', String(S.suppressEdgeSnap));
  }
  function loadEdgeSnapSetting() {
    const peer = S.info?.peerId;
    S.suppressEdgeSnap = !!peer && TD.peerSetting(PEER_EDGE_SNAP, peer) === true;
    if (S.pop === 'custom') syncEdgeSnapSwitch();
  }
  function setEdgeSnapBlocked(next) {
    const peer = S.info?.peerId;
    if (!peer || S.ended || !hasCap('suppressEdgeSnap')) return;
    TD.savePeerSetting(PEER_EDGE_SNAP, peer, next || undefined);
    loadEdgeSnapSetting();
    if (S.suppressEdgeSnap !== next) TD.toast(t('설정을 저장하지 못했습니다'), 'err', { key: PEER_EDGE_SNAP });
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
  /* v1.1+ 확장 항목은 같은 목록 안의 별도 행(.cp-host) — .cp-row 는 v1.0 의 13개 항목 집합을 그대로 가리킵니다 */
  const HOST_ITEMS = new Set(['displayMode', 'hostCurtain', 'loupe', 'pointerPing']);
  function visibilityRow([id, selector, icon]) {
    return h('div', { class: HOST_ITEMS.has(id) ? 'cp-host' : 'cp-row', data: { item: id } }, [
      h('button', { type: 'button', class: 'cp-it', data: { v: id },
        on: { click: () => runItem(selector) } }, [TD.icon(icon, true), h('span', { class: 'ell' })]),
      h('button', { type: 'button', class: 'cp-visibility',
        attrs: { 'aria-controls': selector.slice(1) },
        on: { click: () => saveHidden(S.hidden.includes(id) ? S.hidden.filter(x => x !== id) : [...S.hidden, id]) } },
      [TD.icon('check', true)]),
    ]);
  }
  function renderCustom() {
    const clickLabel = t('클릭으로만 열기');
    const barLabel = t('모니터 바 접기');
    const edgeLabel = t('창 맞춤 방지');
    // Keep interactive nodes mounted across preference broadcasts and language changes.
    let clickSwitch = $('#custom-click-only', cpop);
    if (!clickSwitch) {
      clickSwitch = TD.switchBtn(S.clickOnly, clickLabel, setClickOnly, { id: 'custom-click-only' });
      clickSwitch.setAttribute('aria-describedby', 'click-only-desc');
      const barSwitch = TD.switchBtn(S.barCollapsed, barLabel, setBarCollapsed, { id: 'custom-monitor-bar' });
      barSwitch.setAttribute('aria-describedby', 'monitor-bar-desc');
      const edgeSwitch = TD.switchBtn(S.suppressEdgeSnap, edgeLabel, setEdgeSnapBlocked, { id: 'custom-edge-snap' });
      const list = h('div', { class: 'cp-list', attrs: { role: 'group' } }, ITEMS.map(visibilityRow));
      const help = h('button', { type: 'button', class: 'cp-it cp-help', data: { v: 'help' },
        attrs: { 'aria-haspopup': 'dialog', 'aria-controls': 'hpop' },
        on: { click: () => setPop('help') } }, [TD.icon('help', true), h('span', { class: 'ell' })]);
      cpop.append(
        h('div', { class: 'pp-h' }, [
          h('strong'),
          h('button', { class: 'btn ghost sm cp-find', type: 'button', attrs: { 'aria-haspopup': 'dialog' },
            on: { click: () => quick.openPalette() } }, [TD.icon('search', true), h('span', { class: 'ell' }), h('kbd')]),
        ]),
        h('div', { class: 'cp-body' }, [
          h('div', { class: 'cp-settings' }, [
            h('div', { class: 'cp-mode' }, [
              h('div', {}, [h('strong'), h('p', { id: 'click-only-desc' })]), clickSwitch,
            ]),
            h('div', { class: 'cp-mode cp-pref cp-monitor-bar' }, [
              h('div', {}, [h('strong'), h('p', { id: 'monitor-bar-desc' })]), barSwitch,
            ]),
            h('div', { class: 'cp-mode cp-pref cp-edge-snap' }, [h('strong'), edgeSwitch]),
          ]),
          h('div', { class: 'cp-items' }, [list]),
        ]),
        h('div', { class: 'pp-f' }, [help, h('button', { class: 'btn ghost sm', type: 'button', on: { click: () => saveHidden(TD.DEFAULT_HIDDEN) } })]),
      );
    }
    syncClickSwitch();
    clickSwitch.setAttribute('aria-label', clickLabel);
    syncBarSwitch();
    $('#custom-monitor-bar', cpop).setAttribute('aria-label', barLabel);
    $('.cp-monitor-bar strong', cpop).textContent = barLabel;
    $('#monitor-bar-desc', cpop).textContent = t('왼쪽 손잡이로 열고, 손잡이나 더보기를 끌어 옮깁니다.');
    syncEdgeSnapSwitch();
    const edge = $('#custom-edge-snap', cpop);
    edge.setAttribute('aria-label', edgeLabel);
    edge.dataset.tip = t('화면 끝에서 창이 자동으로 배치되지 않게 합니다.');
    edge.setAttribute('aria-description', edge.dataset.tip);
    $('.cp-edge-snap strong', cpop).textContent = edgeLabel;
    $('.pp-h strong', cpop).textContent = t('툴바 편집');
    const find = $('.cp-find', cpop);
    $('.ell', find).textContent = t('빠른 검색');
    find.setAttribute('aria-label', t('빠른 액션 및 뷰어 기능 검색'));
    find.disabled = !sessionUp();
    $('kbd', find).textContent = quick.viewerKey('search');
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
      TD.setIcon(eye, visible ? 'check' : 'plus');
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
  const { fmtSize } = TD;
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
  // Only the native viewer holds the source handles. A late answer must never
  // arm a new confirmation after this popover or its desktop was replaced.
  let copiedFiles = null, sendingCopied = null;
  function discardCopied(ticket) {
    if (ticket) ipc.discardCopiedFiles(sessionId, ticket).catch(() => {}); // Native expiry is independent.
  }
  function forgetCopiedFiles() {
    const pending = copiedFiles;
    if (!pending) return;
    copiedFiles = null;
    $('#clip-files-review')?.remove();
    clearTimeout(pending.timer);
    if (pending !== sendingCopied) discardCopied(pending.preview?.ticket);
  }
  function maySendCopied() {
    return canFile() && S.controllable && !S.uipi && !S.leaving && !awaitingSnapshot && !recoverySelection && !document.hidden;
  }
  function cancelCopied() {
    forgetCopiedFiles();
    renderClip();
    $('#clip-files')?.focus({ preventScroll: true });
  }
  function copiedError(error) {
    TD.toast(ipc.errText(error, '파일을 보낼 수 없습니다'), 'warn', { key: 'copied-files' });
  }
  async function reviewCopied() {
    if (copiedFiles || sendingCopied || !maySendCopied()) return;
    if (S.pop !== 'clip') setPop('clip');
    const pending = copiedFiles = { generation: S.frameGen, epoch: S.epoch };
    renderClip();
    $('#clip-files')?.focus();
    try {
      const preview = await ipc.prepareCopiedFiles(sessionId);
      if (pending !== copiedFiles) { discardCopied(preview.ticket); return; }
      pending.preview = preview;
      if (!maySendCopied() || pending.generation !== S.frameGen || pending.epoch !== S.epoch) {
        forgetCopiedFiles(); renderClip(); return;
      }
      pending.timer = setTimeout(() => {
        if (pending !== copiedFiles) return;
        cancelCopied();
        copiedError('[td:clipboardFiles.changed]');
      }, 10000);
      renderClip();
      // A repeated Enter that opened the preview must not send it.
      $('#clip-files-cancel')?.focus();
    } catch (error) {
      if (pending !== copiedFiles) return;
      cancelCopied();
      copiedError(error);
    }
  }
  async function confirmCopied(pending) {
    if (pending !== copiedFiles || sendingCopied || !pending.preview) return;
    if (!maySendCopied() || pending.epoch !== S.epoch || pending.generation !== S.frameGen) {
      cancelCopied();
      copiedError('[td:clipboardFiles.changed]');
      return;
    }
    sendingCopied = pending;
    clearTimeout(pending.timer);
    renderClip();
    $('#clip-files')?.focus();
    try {
      const list = await ipc.sendCopiedFiles(sessionId, pending.preview.ticket);
      if (S.ended || S.reconnecting || S.frameGen !== pending.generation) return;
      if (copiedFiles === pending) {
        openFiles(true);
        fileManager.showSent();
      }
      for (const transfer of list) fileManager.progress(transfer);
    } catch (error) {
      if (!S.ended && !S.reconnecting && S.frameGen === pending.generation) copiedError(error);
    } finally {
      if (pending === copiedFiles) forgetCopiedFiles();
      sendingCopied = null;
      renderClip();
    }
  }
  function copiedControls() {
    const pending = copiedFiles;
    if (!pending?.preview || sendingCopied) {
      const busy = !!(pending || sendingCopied);
      const text = sendingCopied ? '파일을 보내는 중…' : pending ? '파일 확인 중…' : '복사한 파일 보내기';
      return h('button', { type: 'button', class: 'btn sm', id: 'clip-files', disabled: !maySendCopied(),
        attrs: { 'aria-busy': String(busy), 'aria-disabled': busy ? 'true' : null, 'data-tip': t('탐색기에서 복사한 파일을 확인한 뒤 보냅니다') },
        on: { click: reviewCopied } }, [TD.icon('file-send', true), t(text)]);
    }
    const { files } = pending.preview;
    const size = fmtSize(files.reduce((sum, file) => sum + file.sizeBytes, 0));
    return h('section', { id: 'clip-files-review', attrs: { 'aria-labelledby': 'clip-files-target' } }, [
      h('strong', { id: 'clip-files-target', text: t('{peer}에 파일 보내기', { peer: peerTitle() }) }),
      h('span', { id: 'clip-files-summary', text: t('파일 {n}개 · {size}', { n: files.length, size }) }),
      h('ul', { class: 'clip-files-list' }, files.map(file => h('li', {}, [
        h('bdi', { class: 'ell', text: file.name, attrs: { 'data-tip': file.name } }),
        h('span', { text: fmtSize(file.sizeBytes) }),
      ]))),
      h('p', { id: 'clip-files-note', text: t('10초 안에 확인하세요. 클립보드가 바뀌면 전송하지 않습니다.') }),
      h('div', { class: 'clip-files-actions' }, [
        h('button', { type: 'button', id: 'clip-files-cancel', class: 'btn sm', text: t('취소'), on: { click: cancelCopied } }),
        h('button', { type: 'button', id: 'clip-files-send', class: 'btn sm primary', text: t('보내기'),
          attrs: { 'aria-describedby': 'clip-files-target clip-files-summary clip-files-note' }, on: { click: () => confirmCopied(pending) } }),
      ]),
    ]);
  }
  // The starting generation identifies the request, not the current display layout.
  const pendingClip = { push: null, pull: null };
  function renderClip() {
    if (S.pop !== 'clip') return;
    if (copiedFiles && (!maySendCopied() || copiedFiles.generation !== S.frameGen || copiedFiles.epoch !== S.epoch)) forgetCopiedFiles();
    if (copiedFiles?.preview && !sendingCopied) {
      // A sync notification must not replace the focused button or scroll the reviewed list.
      const target = $('#clip-files-target');
      if (target) target.textContent = t('{peer}에 파일 보내기', { peer: peerTitle() });
      else clpop.replaceChildren(copiedControls());
      toolbarTools.refresh();
      return;
    }
    const viewOnly = !!(S.info && S.info.viewOnly);
    const pushing = pendingClip.push !== null, pulling = pendingClip.pull !== null;
    const focusedId = clpop.contains(document.activeElement) ? document.activeElement.id : null;
    const sw = TD.switchBtn(S.clipSync, t('자동 동기화 (텍스트 · 이미지)'), (on) => setClipSync(on), { id: 'clip-sync', disabled: S.clipBusy || S.ended });
    if (S.clipBusy) sw.setAttribute('aria-busy', 'true');
    const pathSw = TD.switchBtn(S.clipFilePath, t('보낸 파일 경로 자동 복사'), (on) => setClipFilePath(on), { id: 'clip-file-path', disabled: S.clipFilePathBusy || S.ended });
    if (S.clipFilePathBusy) pathSw.setAttribute('aria-busy', 'true');
    const c = S.clipLast;
    clpop.replaceChildren(
      h('div', { class: 'pp-h' }, [h('strong', { text: t('클립보드') })]),
      h('div', { class: 'pp-row' }, [h('span', { class: 'grow', text: t('자동 동기화 (텍스트 · 이미지)') }), sw]),
      h('div', { class: 'pp-row', attrs: { 'data-tip': t('파일을 보내면 원격 PC의 저장 경로를 원격 클립보드에 자동으로 복사합니다') } }, [h('span', { class: 'grow', text: t('보낸 파일 경로 자동 복사') }), pathSw]),
      h('div', { class: 'pp-btns' }, [
        h('button', { class: 'btn sm', id: 'clip-push', type: 'button', disabled: pushing || viewOnly || S.ended,
          attrs: { 'aria-busy': String(pushing), 'data-tip': viewOnly ? t('보기 전용 연결에서는 보낼 수 없습니다') : t('이 PC에서 복사한 텍스트 · 이미지를 원격 PC로') },
          on: { click: () => clipAct('push') } }, [TD.icon('upload', true), t('내 클립보드 보내기')]),
        h('button', { class: 'btn sm', id: 'clip-pull', type: 'button', disabled: pulling || viewOnly || S.ended,
          attrs: { 'aria-busy': String(pulling), 'data-tip': viewOnly ? t('보기 전용 연결에서는 가져올 수 없습니다') : t('원격 PC에서 복사한 내용을 이 PC 클립보드로') },
          on: { click: () => clipAct('pull') } }, [TD.icon('download', true), t('원격 클립보드 가져오기')]),
      ]),
      copiedControls(),
      h('div', { class: 'pp-last', attrs: { 'aria-live': 'polite' } }, c
        ? [TD.icon(c.direction === 'send' ? 'upload' : 'download', true), h('span', { class: 'pp-last-k', text: c.direction === 'send' ? t('보냄') : t('받음') }), h('span', { class: 'ell grow', text: clipSummary(c), attrs: { 'data-tip': clipSummary(c) } }), h('span', { class: 'pp-ago', text: ago(c.at) })]
        : [TD.icon('clipboard', true), h('span', { class: 'ell grow muted', text: t('아직 주고받은 내용이 없습니다') })]),
    );
    if (focusedId) { const el = clpop.querySelector('#' + focusedId); if (el && !el.disabled) el.focus(); }
    toolbarTools.refresh();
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
  async function setClipFilePath(on) {
    if (S.clipFilePathBusy) return;
    const prev = S.clipFilePath;
    S.clipFilePath = on; S.clipFilePathBusy = true; renderClip();
    try {
      const saved = newestPrefs(await ipc.setAutoCopySentFilePath(on));
      if (saved && typeof saved.autoCopySentFilePath === 'boolean') S.clipFilePath = saved.autoCopySentFilePath;
      TD.toast(S.clipFilePath ? t('보낸 파일 경로 자동 복사 켜짐') : t('보낸 파일 경로 자동 복사 꺼짐'), 'ok', { key: 'clip-file-path' });
    } catch (e) {
      S.clipFilePath = S.prefsSnapshot?.autoCopySentFilePath ?? prev;
      TD.toast(t('보낸 파일 경로 자동 복사 설정을 바꾸지 못했습니다') + ' · ' + ipc.errText(e), 'err', { key: 'clip-file-path' });
    }
    S.clipFilePathBusy = false; renderClip();
  }
  async function clipAct(kind) {
    if (!canTransfer() || S.leaving || S.info.viewOnly || pendingClip[kind] !== null) return;
    const generation = pendingClip[kind] = S.frameGen;
    const current = () => pendingClip[kind] === generation && canTransfer() && !S.leaving;
    const btn = $(kind === 'push' ? '#clip-push' : '#clip-pull');
    if (btn) { btn.disabled = true; btn.setAttribute('aria-busy', 'true'); }
    try {
      const ok = kind === 'push' ? await ipc.clipboardPush(sessionId) : await ipc.clipboardPull(sessionId);
      if (!current()) return;
      if (ok === false) TD.toast(kind === 'push' ? t('보낼 클립보드 내용이 없습니다') : t('원격 클립보드에 가져올 내용이 없습니다 · 파일은 파일 전송을 이용하세요'), 'warn', { key: 'clip' });
      else TD.toast(kind === 'push' ? t('내 클립보드를 보냈습니다') : t('원격 클립보드를 가져왔습니다 · 바로 붙여넣을 수 있습니다'), 'ok', { key: 'clip' });
    } catch (e) {
      if (current()) TD.toast(ipc.errText(e), TD.i18n.code(ipc.rawErr(e)) === 'clipboard.empty' ? 'warn' : 'err', { key: 'clip' });
    } finally {
      if (pendingClip[kind] === generation) {
        pendingClip[kind] = null;
        renderClip();
      }
    }
  }
  function syncClipBtn() {
    if (S.reconnecting || S.ended) pendingClip.push = pendingClip.pull = null;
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
  const multiWin = () => hasCap('multiMonitorStream');
  const inWin = (id) => S.winIds.includes(id);
  let winGen = 0, pendingWinIds = null, detaching = false, monitorTail = Promise.resolve();
  let refreshing = false, refreshPending = false;
  let awaitingSnapshot = true, recoverySelection = null, snapshotFailures = 0;
  const targetIds = () => pendingWinIds || S.winIds;
  const elsewhere = (id) => !inWin(id) && !targetIds().includes(id) && S.openIds.includes(id);
  const isSplit = () => S.winIds.length > 1;
  const isZen = () => isSplit() && S.zenMid != null && panes.has(S.zenMid);
  const hasSibling = () => ipc.isTauri && S.openIds.length > S.winIds.length;
  let regionsFrame = 0, regionsPublished = false, dragViewport = null;
  // The preference is shared; revealing a bar belongs to just this pane and window.
  let expandedBar = null, barRetractTimer = 0, barInside = false;
  const canMoveBar = () => !S.buttons.size && !paneDrag && !drag && !picker.active() &&
    !TD.monitorMenu.active() && !TD.dialogOpen() && !toolbarTools.dragging() && !S.reconnecting && !S.ended;
  const barInput = {
    swallow: e => K.swallow.add(resolveCode(e)),
    prepare() {
      if (S.pop) setPop(null);
      if (S.pressed.size || mods.sent().length) releaseAll();
      focusCanvas();
    },
  };
  const monitorPosition = TD.edgePosition.create({
    field: 'monitorY', place: scheduleTags, allowed: canMoveBar, ...barInput,
    dropped() {
      barInside = !!expandedBar?.badge.matches(':hover');
      scheduleBarRetract();
    },
  });
  function clearBarRetract() {
    if (barRetractTimer) { clearTimeout(barRetractTimer); barRetractTimer = 0; }
  }
  function scheduleBarRetract() {
    clearBarRetract();
    if (!expandedBar || S.clickOnly || barInside || paneDrag || monitorPosition.moving() || TD.monitorMenu.active() || TD.dialogOpen()) return;
    if (expandedBar.badge.querySelector(':focus-visible')) return;
    barRetractTimer = setTimeout(() => {
      barRetractTimer = 0;
      if (!expandedBar || S.clickOnly || barInside || paneDrag || monitorPosition.moving() || TD.monitorMenu.active() || TD.dialogOpen()) return;
      if (expandedBar.badge.querySelector(':focus-visible')) return;
      setExpandedBar(null);
    }, RETRACT_MS);
  }
  function syncPaneBar(p) {
    const folded = S.barCollapsed && isSplit();
    const open = p === expandedBar;
    const hadFocus = p.badge.contains(document.activeElement);
    p.badge.classList.toggle('bar-folded', folded);
    p.badge.classList.toggle('bar-open', folded && open);
    // Keep the same geometry for toolbar avoidance even when the buttons are not hit targets.
    p.controls.inert = folded && !open;
    if (!folded) {
      if (p.toggleCue) { p.toggleCue.destroy(); p.toggleCue = null; }
      if (p.toggle) {
        p.toggle.remove();
        p.toggle = null;
        if (hadFocus && isSplit()) p.more.focus({ preventScroll: true });
      }
      return;
    }
    if (!p.toggle) {
      p.toggle = h('button', { type: 'button', class: 'ptag-toggle edge-cue',
        attrs: { 'aria-controls': p.controls.id },
        on: {
          pointerenter: e => {
            if (S.clickOnly || e.pointerType !== 'mouse' || e.buttons || !canMoveBar()) return;
            clearBarRetract();
            barInside = true;
            setExpandedBar(p);
          },
          click: e => {
            clearBarRetract();
            const closing = expandedBar === p;
            if (e.detail) focusCanvas();
            setExpandedBar(closing ? null : p);
          },
        },
      });
      p.badge.prepend(p.toggle);
      monitorPosition.bind(p.toggle, () => monitorTravel(p));
      p.toggleCue = TD.edgeCue(p.toggle, e => {
        if (!canMoveBar() || (isZen() && S.zenMid !== p.mid)) return false;
        const r = p.toggle.getBoundingClientRect();
        return r.height > 0 && e.clientX >= r.left && e.clientX <= r.left + 36 &&
          e.clientY >= r.top - 8 && e.clientY <= r.bottom + 8;
      });
    }
    const hiddenByZen = isZen() && S.zenMid !== p.mid;
    p.badge.inert = hiddenByZen;
    const m = monById(p.mid);
    const action = t(open ? '모니터 바 접기' : '모니터 바 펼치기');
    p.toggle.textContent = '';
    p.toggle.setAttribute('aria-label', monName(m) + ' · ' + action);
    p.toggle.dataset.tip = p.toggle.getAttribute('aria-label') + ' · ' + t('위아래로 끌어 이동');
    p.toggle.setAttribute('aria-expanded', String(open));
    p.toggle.inert = open || hiddenByZen;
    if (open || hiddenByZen) p.toggleCue?.hide();
    if (hadFocus && !open) {
      p.toggleCue?.reveal();
      p.toggle.focus({ preventScroll: true });
    }
  }
  function setExpandedBar(next) {
    if (next === expandedBar) return;
    clearBarRetract();
    const previous = expandedBar;
    expandedBar = next;
    if (!next) barInside = false;
    TD.tooltip.hide();
    if (previous) syncPaneBar(previous);
    if (next) syncPaneBar(next);
    scheduleTags();
  }
  function resetPaneActions() {
    monitorPosition.cancel();
    TD.monitorMenu.close(false);
    cancelPaneDrag();
    setExpandedBar(null);
  }
  function dismissPaneBar(e) {
    if (expandedBar && !paneDrag && !monitorPosition.moving() && !TD.monitorMenu.active() &&
        !expandedBar.badge.contains(e.target)) setExpandedBar(null);
  }
  window.addEventListener('pointerdown', dismissPaneBar, { capture: true, passive: true });
  window.addEventListener('focusin', dismissPaneBar);
  document.documentElement.addEventListener('pointerleave', () => {
    if (expandedBar) { barInside = false; scheduleBarRetract(); }
  });
  function applyZenClasses() {
    const active = isZen();
    panesEl.classList.toggle('zen', active);
    if (active) panesEl.dataset.zenPane = String(S.zenMid);
    else delete panesEl.dataset.zenPane;
    for (const p of panes.values()) {
      const hiddenByZen = active && p.mid !== S.zenMid;
      p.el.classList.toggle('is-zen', active && p.mid === S.zenMid);
      p.badge.inert = hiddenByZen;
      if (hiddenByZen) p.toggleCue?.hide();
    }
  }
  function setZen(mid) {
    if (!isSplit()) mid = null;
    const next = mid != null && panes.has(mid) ? mid : null;
    if (S.zenMid === next) { applyZenClasses(); return; }
    setExpandedBar(null);
    if (next != null) {
      cancelPaneDrag();
      finishDrag();
      setPop(null);
      if (S.activeMid !== next) setActive(next);
    }
    S.zenMid = next;
    applyZenClasses();
    invalidateRects();
    renderPanes();
    focusCanvas();
  }
  function toggleZen(mid = S.activeMid) {
    if (!isSplit()) return;
    setZen(isZen() && (mid == null || S.zenMid === mid) ? null : (mid != null && panes.has(mid) ? mid : S.activeMid));
  }
  // The fit rectangle can change without a canvas resize when panes swap places.
  function invalidateRects() {
    dragViewport = null;
    for (const p of panes.values()) { p.rect = null; p.paneRect = null; }
    scheduleTags();
    scheduleDragRegions();
  }
  function paneBounds(p) {
    if (p.paneRect) return p.paneRect;
    const box = p.el.getBoundingClientRect();
    if (!box.width || !box.height) return null;
    if (S.scale !== 'actual') return p.paneRect = box;
    const view = p.canvas.parentElement;
    // Subtract only the scrollbars; clientWidth alone rounds away fractional CSS pixels.
    return p.paneRect = { left: box.left, top: box.top,
      right: box.right - (view.offsetWidth - view.clientWidth), bottom: box.bottom - (view.offsetHeight - view.clientHeight) };
  }
  // Once the center is chosen, the 26 px buttons and the 32 px cue always
  // straddle the same line. Allow for the taller cue even when it is hidden.
  const barHalf = 13, cueHalf = 16, barEdge = 8;
  const barTopRoom = barEdge + cueHalf + barHalf;
  function monitorTravel(p) {
    const frame = p.el.getBoundingClientRect(), height = frame.height;
    const m = monById(p.mid);
    let inset = barEdge, resting = Math.min(60, Math.max(16, height * .056));
    let above, below;
    if ((isZen() || S.fullscreen) && m?.height) {
      const scale = S.scale === 'actual' ? 1 / (devicePixelRatio || 1) : Math.min(frame.width / m.width, height / m.height);
      const band = Math.max(0, (height - m.height * scale) / 2);
      // The host taskbar occupies 48 logical pixels at its display scale.
      above = Math.ceil(band + 48 * (m.dpiScalePercent || 100) / 100 * scale) + cueHalf - barHalf + 1;
      below = Math.floor(band) - cueHalf - barHalf - 1;
      if (below < barEdge) inset = above;
      resting = inset;
    }
    const travel = Math.max(0, height - barTopRoom - inset);
    const initial = Math.max(0, Math.min(travel, height - barTopRoom - resting));
    let top = monitorPosition.offset(travel, initial);
    // In a tall letterbox the handle may be above or below the taskbar, but
    // a saved position from a different layout must never land on top of it.
    if (below >= barEdge) {
      const gap = height - barTopRoom - top;
      if (gap > below && gap < above) {
        top = height - barTopRoom - (gap - below < above - gap ? below : above);
      }
    }
    return { frame, travel, top };
  }
  let tagFrame = 0;
  function scheduleTags() { if (!tagFrame) tagFrame = requestAnimationFrame(liftTags); }
  function liftTags() {
    tagFrame = 0;
    const bar = OV.open && (S.clickOnly || toolbarTools.pinned()) ? tb.getBoundingClientRect() : null;
    quick.avoidToolbar(bar);
    if (!isSplit()) return;
    for (const p of panes.values()) {
      if (isZen() && p.mid !== S.zenMid) continue;
      const { frame, top } = monitorTravel(p);
      let bottom = Math.max(0, frame.height - barTopRoom - top);
      // Avoid a pinned toolbar without persisting its temporary displacement.
      if (bar) {
        const r = p.controls.getBoundingClientRect(), center = frame.bottom - bottom - barHalf;
        if (frame.left < bar.right && r.right > bar.left && center - cueHalf < bar.bottom && center + cueHalf > bar.top) {
          const above = bar.top - 4 - cueHalf, below = bar.bottom + 4 + cueHalf;
          if (above - cueHalf >= frame.top) bottom = frame.bottom - above - barHalf;
          else if (below + cueHalf <= frame.bottom) bottom = frame.bottom - below - barHalf;
        }
      }
      if (p.barBottom !== bottom) {
        p.barBottom = bottom;
        p.badge.style.setProperty('--bar-bottom', bottom + 'px');
      }
    }
  }
  const canvasBounds = new ResizeObserver(invalidateRects);
  window.addEventListener('scroll', invalidateRects, { capture: true, passive: true });
  function makePane(mid) {
    let el = seedPane;
    seedPane = null;
    if (!el) el = h('div', { class: 'pane' });
    let cv = el.querySelector('canvas');
    if (!cv) { cv = h('canvas', { class: 'rc', attrs: { width: '1280', height: '720', tabindex: '-1', 'aria-roledescription': t('원격 데스크톱') } }); el.append(h('div', { class: 'pane-view' }, [cv])); }
    if (document.hidden) cv.width = cv.height = 0;
    const tag = h('button', { class: 'ptag', type: 'button' });
    const zenBtn = h('button', { class: 'ptag-zen', type: 'button', on: {
      pointerdown: (e) => { e.stopPropagation(); },
      click: (e) => { e.stopPropagation(); toggleZen(mid); },
    } });
    const more = h('button', { class: 'ptag-more', type: 'button', attrs: { 'aria-haspopup': 'menu', 'aria-expanded': 'false' } }, [TD.icon('more', true)]);
    const controls = h('div', { class: 'ptag-controls', id: 'monitor-bar-' + mid }, [tag, zenBtn, more]);
    const badge = h('div', { class: 'pane-badge' }, [controls]);
    el.append(badge);
    el.dataset.mon = String(mid);
    el.classList.add('waiting');
    const pane = { mid, el, canvas: cv, ctx: cv.getContext('2d', { alpha: false }), tag, zenBtn, more, badge, controls, toggle: null, toggleCue: null, video: null, videoHealth: typeof TD.frame?.createCodecHealth === 'function' ? TD.frame.createCodecHealth() : null, activeCodec: null, lastGoodSeq: 0, pendingVideoSeq: 0, gotFrame: false, pulling: false, pendingPull: 0, lastRead: 0, lastFrameAt: 0, hostCursorBaked: false, hostCursorBakedAt: 0, hostCursorShape: 'default', failures: 0, failSince: 0, retryAt: 0, needsBaseline: false, raw: null };
    canvasBounds.observe(cv);
    syncActualSize(pane);
    bindPane(pane);
    bindPaneTag(pane);
    return pane;
  }
  // What everything below needs: a session that is up and shared, and with a screen to work on. Each adds only its own conditions.
  const sessionUp = () => !!S.info && !S.ended && !S.reconnecting && !S.privacyPaused;
  const sessionReady = () => sessionUp() && S.display === 'ready';
  const canApplyHostCursor = () => sessionReady() && !S.info.viewOnly;
  function clearHostCursorBaked(p) {
    if (!p) return;
    p.hostCursorBaked = false;
    p.hostCursorBakedAt = 0;
    p.canvas.classList.remove('host-cursor-baked');
  }
  function clearHostCursor(p) {
    if (!p) return;
    clearHostCursorBaked(p);
    p.hostCursorShape = 'default';
    delete p.canvas.dataset.cursor;
  }
  // The host repeats a cursor only when it changes. It can arrive before its pane is there: after a reconnect, or while
  // the monitors of this window change. The last one per monitor waits for that. Whatever clears the cursors also drops these.
  const keptCursors = new Map(); // monitorId → event
  function clearAllHostCursors() {
    keptCursors.clear();
    for (const p of panes.values()) clearHostCursor(p);
  }
  function syncHostCursor(p) {
    if (!p) return;
    if (!canApplyHostCursor()) {
      clearHostCursor(p);
      return;
    }
    if (p.hostCursorBaked) {
      p.canvas.classList.add('host-cursor-baked');
      delete p.canvas.dataset.cursor;
      return;
    }
    p.canvas.classList.remove('host-cursor-baked');
    if (p.hostCursorShape && p.hostCursorShape !== 'default') {
      p.canvas.dataset.cursor = p.hostCursorShape;
    } else {
      delete p.canvas.dataset.cursor;
    }
  }
  function onHostCursorState(ev) {
    if (!ev || ev.sessionId !== sessionId) return;
    if (ev.monitorId == null) {
      if (ev.bakedInVideo !== true) clearAllHostCursors();
      return;
    }
    if (!Number.isInteger(ev.monitorId)) return;
    const p = panes.get(ev.monitorId);
    if (!canApplyHostCursor()) {
      clearHostCursor(p);
      return;
    }
    if (!p || recoverySelection || pendingWinIds) keptCursors.set(ev.monitorId, ev);
    else keptCursors.delete(ev.monitorId);
    if (p) showHostCursor(p, ev);
  }
  function showHostCursor(p, ev) {
    const shape = typeof ev.shape === 'string' && REMOTE_CURSOR_SHAPES.has(ev.shape) ? ev.shape : 'default';
    p.hostCursorShape = shape;
    if (ev.bakedInVideo === true) {
      if (!p.hostCursorBaked) {
        p.hostCursorBaked = true;
        p.hostCursorBakedAt = performance.now();
        wakeWatchdogFast();
      }
    } else {
      p.hostCursorBaked = false;
      p.hostCursorBakedAt = 0;
    }
    syncHostCursor(p);
  }
  function removePane(p) {
    clearHostCursor(p);
    if (p.toggleCue) { p.toggleCue.destroy(); p.toggleCue = null; }
    if (p.video) { p.video.close(); p.video = null; }
    p.activeCodec = null;
    canvasBounds.unobserve(p.canvas);
    p.el.remove();
    // A rearranged pane keeps its canvas and pixels.
    p.canvas.width = 0;
    p.canvas.height = 0;
  }
  function layoutPanes(ids) {
    monitorPosition.cancel();
    TD.monitorMenu.close(false);
    clearBarRetract();
    barInside = false;
    expandedBar = null;
    orderRevision++;
    cancelPaneDrag();
    finishDrag();
    hidePingRing();
    for (const p of panes.values()) clearHostCursor(p);
    mods.touch(); // A key that is down now was not meant for the screens that come. With the focus on the page itself no event tells it.
    const want = Array.from(new Set(ids)).filter(id => monById(id)).slice(0, 4);
    if (!want.length) {
      // 0모니터(§11.3): 창은 유지하고 화면만 비움 → waitingDisplay 카드
      if (!mons().length) {
        S.zenMid = null;
        for (const p of panes.values()) { clearPane(p); removePane(p); }
        panes.clear(); S.keyAsked.clear(); S.winIds = []; S.gotFrame = false; installLayout(); applyZenClasses(); stage.classList.remove('split');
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
    if (metricsRead && metricsRead.monitor !== S.activeMid) renderChip();
    if (want.length < 2 || (S.zenMid != null && !want.includes(S.zenMid))) S.zenMid = null;
    S.gotFrame = want.some((mid) => panes.get(mid).gotFrame);
    stage.classList.toggle('split', want.length > 1);
    installLayout();
    applyZenClasses();
    renderPanes();
    if (canApplyHostCursor()) for (const [mid, p] of panes) {
      if (keptCursors.has(mid)) showHostCursor(p, keptCursors.get(mid));
      keptCursors.delete(mid);
    }
    try { const q = new URLSearchParams(location.search); q.set('monitorId', String(S.activeMid)); history.replaceState(null, '', '?' + q.toString()); } catch (e) { /* file:// 등 */ }
  }
  function renderPanes() {
    const n = S.winIds.length;
    renderPaneCodecs();
    for (const p of panes.values()) {
      const m = monById(p.mid);
      const on = p.mid === S.activeMid;
      p.el.classList.toggle('active', on);
      const label = m ? monLabel(m) + ' · ' + m.width + '×' + m.height : '';
      const tip = isSplit() ? t('분할선에 놓아 끼우기 · 중앙에 놓아 교환 · 더블클릭으로 주 영역과 교체') : t('모니터 메뉴');
      p.badge.hidden = !isSplit();
      syncPaneBar(p);
      const zenOn = isZen() && p.mid === S.zenMid;
      p.zenBtn.hidden = !isSplit();
      p.zenBtn.textContent = t(zenOn ? '분할로 복귀' : '확대');
      p.zenBtn.setAttribute('aria-pressed', String(zenOn));
      const zenTip = t(zenOn ? '분할 보기로 복귀 (Esc 두 번 / Ctrl+Alt+Z)' : '이 모니터 전체로 확대 (Ctrl+Alt+Z)');
      p.zenBtn.dataset.tip = zenTip;
      p.zenBtn.setAttribute('aria-label', monName(m) + ' · ' + zenTip);
      p.more.dataset.tip = t('모니터 메뉴') + ' · ' + t('위아래로 끌어 이동');
      p.more.setAttribute('aria-label', monName(m) + ' · ' + t('모니터 메뉴'));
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
    if (isZen() && S.zenMid !== mid) { S.zenMid = mid; applyZenClasses(); invalidateRects(); }
    S.activeCodec = panes.get(mid)?.activeCodec || null;
    renderPanes(); renderSeg(); renderMoveButton(); renderChip(); syncChipTip(); setTitle();
    if (S.pop === 'q') renderPop(); // the tips of the codecs tell about the active monitor
    if (S.pop === 'res' && R.mid !== mid) loadModes(); // An open resolution menu acts on the monitor it lists.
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
    clearAllHostCursors();
    // Keep streams and canvases alive, even when inserting a new row or column.
    const end = panesEl.querySelector('.split-sash');
    for (const id of ids) panesEl.insertBefore(panes.get(id).el, end);
    S.winIds = ids;
    invalidateRects();
    TD.layout.place(S.info.peerId, mons(), ids);
    S.activeMid = active;
    if (wasActive !== active) renderChip();
    if (choice !== template) installLayout(choice, restore);
    else saveSplit();
    const revision = ++orderRevision;
    rememberLayout(true); renderPanes(); renderSeg(); setTitle();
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
  function openPaneMenu(p, anchor = p.more, point = null) {
    if (S.buttons.size || paneDrag || drag || pendingWinIds || detaching || S.ended || S.reconnecting) return;
    setPop(null);
    releaseAll();
    clearBarRetract();
    if (!point && p.toggle && anchor === p.more && p.controls.inert) setExpandedBar(p);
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
      add('monitor-bar', S.barCollapsed ? 'pin' : 'arrow-down', t(S.barCollapsed ? '모니터 바 항상 표시' : '모니터 바 접기'),
        () => setBarCollapsed(!S.barCollapsed), S.barBusy ? t('진행 중인 조작을 먼저 마치세요') : '');
      if (i) add('main', 'switch', t('주 영역과 교환'), () => swapPaneSlots(id, S.winIds[0]));
      if (i) add('before', 'arrow-up', t('한 칸 앞으로'), () => swapPaneSlots(id, S.winIds[i - 1]));
      if (i < S.winIds.length - 1) add('after', 'arrow-down', t('한 칸 뒤로'), () => swapPaneSlots(id, S.winIds[i + 1]));
      const plan = TD.layout.between(S.winIds, template[0], id);
      if (plan) add('between', 'split', t('사이에 넣기'), () => applyPaneDrop(id, plan));
    }
    TD.monitorMenu.open(anchor, monName(monById(id)), menu, e => K.swallow.add(resolveCode(e)), point, () => {
      if (expandedBar === p) scheduleBarRetract();
    });
  }
  function bindPaneTag(p) {
    monitorPosition.bind(p.more, () => monitorTravel(p));
    const tag = p.tag;
    tag.addEventListener('pointerdown', e => {
      e.stopPropagation(); e.preventDefault();
      if (!isSplit() || isZen() || !e.isPrimary || e.button !== 0 || drag || paneDrag || pendingWinIds || detaching ||
          S.buttons.size || S.ended || S.reconnecting || TD.dialogOpen() || picker.active()) return;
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
      if (isSplit() && !isZen()) swapPaneSlots(p.mid, S.winIds[0]);
    });
    tag.addEventListener('click', e => {
      if (!e.detail) { setActive(p.mid); focusCanvas(); }
    });
    p.badge.addEventListener('pointerenter', () => {
      if (expandedBar === p) { barInside = true; clearBarRetract(); }
    });
    p.badge.addEventListener('pointerleave', () => {
      if (expandedBar === p) { barInside = false; scheduleBarRetract(); }
    });
    p.badge.addEventListener('contextmenu', e => {
      e.preventDefault(); e.stopPropagation();
      const target = e.target.closest('button') || (p.toggle && p.controls.inert ? p.toggle : p.more);
      openPaneMenu(p, target, { x: e.clientX, y: e.clientY });
    });
    p.badge.addEventListener('keydown', e => {
      if (e.key === 'ContextMenu' || (e.shiftKey && e.key === 'F10')) {
        e.preventDefault(); e.stopPropagation();
        const target = e.target.closest('button') || (p.toggle && p.controls.inert ? p.toggle : p.more);
        openPaneMenu(p, target);
      }
    });
    p.more.addEventListener('click', () => openPaneMenu(p));
  }
  window.addEventListener('blur', resetPaneActions);
  window.addEventListener('resize', resetPaneActions);
  // The state of the modifier keys follows every event, whatever has the focus and whoever handles it.
  // This is the only place that notes what else happens while one is down. A feature that uses one has nothing to do.
  let lifted = null;
  window.addEventListener('keydown', e => mods.down(e), true);
  window.addEventListener('keyup', e => { lifted = mods.up(e); }, true);
  for (const name of ['pointerdown', 'pointermove', 'pointerup', 'pointercancel', 'wheel']) window.addEventListener(name, e => mods.pointer(e), { capture: true, passive: true });
  for (const name of ['focusin', 'focusout', 'touchstart', 'dragenter', 'drop']) window.addEventListener(name, () => mods.touch(), { capture: true, passive: true });
  // While the connection ends, no key reloads or prints the page or moves the focus. Once the notice is there, Tab leads to its button.
  window.addEventListener('keydown', e => {
    if (!(leavingNow() && (e.code === 'F5' || e.key === 'BrowserRefresh' || (e.code === 'Tab' && !mayClose()) ||
        (e.ctrlKey && !e.altKey && (/^Key[RP]$/.test(e.code) || /^[rp]$/i.test(e.key)))))) return;
    e.preventDefault();
    // One of these keys can be the disconnect shortcut. It closes the window then, like the button.
    if (mayClose() && !e.repeat && localAction(e) === disconnect) disconnect();
  }, true);
  // One Escape belongs to the remote PC. Only two quick ones in a row end the enlarged view.
  const ZEN_ESC_MS = 500;
  let zenEscAt = -Infinity;
  function endsZen(e) {
    if (e.repeat) return false;
    const twice = e.timeStamp - zenEscAt <= ZEN_ESC_MS;
    zenEscAt = twice ? -Infinity : e.timeStamp;
    return twice;
  }
  window.addEventListener('pointerdown', () => { zenEscAt = -Infinity; }, { capture: true, passive: true });
  // Handle Escape before a tooltip or a focused separator consumes it.
  window.addEventListener('keydown', e => {
    if (e.key !== 'Escape') zenEscAt = -Infinity;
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
    if (e.ctrlKey && e.altKey && !e.shiftKey && !e.metaKey && (e.code === 'KeyZ' || e.key.toLowerCase() === 'z')
        && !e.isComposing && !TD.dialogOpen() && !TD.monitorMenu.active() && !picker.active()
        && !typingTarget(document.activeElement) && S.pop !== 'help') {
      if (isSplit()) {
        e.preventDefault();
        e.stopImmediatePropagation();
        K.swallow.add(resolveCode(e));
        if (!e.repeat) toggleZen(S.activeMid);
        return;
      }
    }
    if (e.key !== 'Escape' || e.ctrlKey || e.shiftKey || e.altKey || e.metaKey ||
        TD.dialogOpen() || TD.monitorMenu.active() || picker.active() || toolbarTools.dragging()) return;
    if (paneDrag) cancelPaneDrag();
    else if (fileManager.cancelDrag()) { /* Only the drag ends. The card stays open. */ }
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
    } else if (!drag && expandedBar && (expandedBar.badge.contains(e.target) || isCanvas(e.target) || e.target === document.body)) {
      setExpandedBar(null);
    } else if (!drag && isZen() && endsZen(e)) {
      setZen(null);
    } else if ((isCanvas(e.target) || e.target === document.body) && localAction(e)) return;
    else if (OV.open && !drag && (S.clickOnly || ov.contains(e.target)) && !$('#qa-dock').contains(e.target) &&
      !$('#qa-dock.open[data-mode="drawer"]') && $('#rail-pop').hidden) ovSnapClose();
    else return;
    K.swallow.add(resolveCode(e));
    TD.tooltip.hide();
    e.preventDefault();
    e.stopPropagation();
  }, true);
  let preserveSavedLayout = false;
  function rememberLayout(explicit = false) {
    if (!S.info || !S.winIds.length || S.ended || S.reconnecting) return;
    if (explicit) preserveSavedLayout = false;
    else if (preserveSavedLayout) return;
    TD.layout.remember(S.info.peerId, mons(), S.winIds, S.openIds);
  }

  /* ---------- 모니터: 1·2·3·VDD 세그먼트 · 스플릿 · 새 창 분리 ---------- */
  function renderSeg() {
    scheduleDragRegions();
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
      const tip = name + (split && !away ? '\n' + t(mine ? '누르면 분할에서 뺌' : '누르면 분할에 추가') : current ? '\n' + t('모니터 메뉴') : '');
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
    noFreeSlot: '원격 PC에 쓸 수 있는 가상 모니터가 없습니다 · 원격 PC가 화면 복제 중이면 ‘확장’으로 바꾸고, 아니면 Virtual Driver Control에서 화면 수를 늘려 주세요',
    restartRequired: '원격 PC 재시작 후 MttVDD 드라이버를 사용할 수 있습니다',
    enumerationError: '원격 PC에서 모니터를 확인하지 못했습니다 · 원격 PC 설정 › 시스템·VDD에서 드라이버 상태를 확인하세요',
  };
  function vddReason() {
    if (!sessionUp()) return sessionBlock();
    if (S.info?.viewOnly) return t('보기 전용에서는 가상 모니터를 변경할 수 없습니다');
    if (S.display === 'desktopHeld') return t('원격 PC에서 보안(UAC) 화면을 처리하고 있습니다');
    if (S.vddBusy) return S.vddBusy === 'remove' ? t('가상 모니터 제거 중…') : t('처리 중…');
    const reason = S.info?.vddUnavailableReason;
    // The app makes four at most. The host sends the same reason, but more displays in the driver would not help.
    if (reason === 'noFreeSlot' && S.info.managedVirtualIds?.length >= 4) return t(TD.i18n.CODES['vdd.limit']);
    if (reason === 'noFreeSlot' && S.info.managedVirtualIds?.some(canRemoveVdd)) return t(TD.i18n.CODES['vdd.noFreeSlot']);
    return t(Object.hasOwn(VDD_REASONS, reason) ? VDD_REASONS[reason] : '지금은 가상 모니터를 추가할 수 없습니다');
  }
  const vddLive = () => sessionUp() && !S.info.viewOnly && !S.vddBusy && S.display !== 'desktopHeld';
  const canAddVdd = () => vddLive() && S.info.canAddVirtualDisplay === true;
  const canRemoveVdd = (id) => vddLive() && S.info.canRemoveVirtualDisplay && S.info.managedVirtualIds?.includes(id) && !monById(id)?.isPrimary;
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
  async function changeVdd(kind, operation, success, failure) {
    S.vddBusy = kind; renderVddBtns(); drawCard();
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
    if (canAddVdd()) return changeVdd('add', () => ipc.addVirtualMonitor(sessionId, w, hh, 60),
      t('가상 모니터를 추가했습니다 · {w}×{h}', { w, h: hh }), t('가상 모니터를 추가하지 못했습니다'));
  }
  function removeVdd(mid) {
    if (canRemoveVdd(mid)) return changeVdd('remove', async () => {
      await releaseAll();
      return ipc.removeVirtualMonitor(sessionId, mid);
    }, t('가상 모니터를 제거했습니다'), t('가상 모니터를 제거하지 못했습니다'));
  }
  function invalidateWindowRead() {
    ++winGen;
    if (refreshing) refreshPending = true;
  }
  // Only the window that shows a monitor may keep or revert its new resolution, so the monitor has to stay until then.
  function awaitsModeAnswer(leaves) {
    const mid = R.pending ? R.pending.mid : R.busy ? R.mid : null;
    if (mid == null || !inWin(mid) || !leaves(mid)) return false;
    setPop(null);
    TD.toast(t(MODE_CODES.pendingConfirm), 'warn', { key: 'res' });
    return true;
  }
  function setMonitors(ids) {
    if (!S.info || S.ended || detaching || awaitsModeAnswer(mid => !ids.includes(mid))) return Promise.resolve(false);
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
      refreshPending = true;
      TD.toast(ipc.errText(e), 'err', { key: 'monitors' });
      return false;
    }
    S.openIds = Array.from(new Set(S.openIds.filter(id => !before.includes(id)).concat(S.winIds)));
    renderToolbar(); setTitle();
    rememberLayout(true);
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
  const layouts = {
    2: [
      ['cols-2', '좌 / 우', '1:1', { x: 50 }],
      ['left-70', '왼쪽 크게', '7:3', { x: 68 }],
      ['right-70', '오른쪽 크게', '3:7', { x: 32 }],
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
    const cleanRatios = {};
    for (const [k, v] of Object.entries(ratios)) {
      if (Number.isFinite(v) && v >= 15 && v <= 85) cleanRatios[k] = v;
    }
    TD.layout.saveSplit(S.info.peerId, mons(), S.winIds, { template: template[0], ratios: cleanRatios });
  }
  function savedSplit() {
    const pref = TD.layout.savedSplit(S.info.peerId, mons(), S.winIds);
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
    // Never clamp or persist ratios while a hidden WebView2 still reports a 0x0 viewport.
    if (dims.x < 32 || dims.y < 32) return;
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
      if (isZen() || paneDrag || drag || e.button !== 0 || !e.isPrimary) return;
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
    el.addEventListener('dblclick', e => { e.stopPropagation(); if (!isZen()) resetRatio(key[0]); });
    el.addEventListener('keydown', e => {
      if (isZen()) return;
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
  const panesBounds = typeof ResizeObserver === 'function'
    ? new ResizeObserver(() => { invalidateRects(); if (template) paintRatios(); })
    : null;
  if (panesBounds) {
    panesBounds.observe(panesEl);
    window.addEventListener('resize', invalidateRects);
  } else window.addEventListener('resize', paintRatios);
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
        on: { click: () => { installLayout(option); rememberLayout(true); renderSplit(); } } },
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
        layoutPanes(splitOrder(S.winIds)); rememberLayout(true); renderSeg(); setTitle();
      } } });
    const resetSize = h('button', { class: 'btn ghost sm', type: 'button', data: { v: 'reset' }, text: t('비율 초기화'),
      on: { click: () => { installLayout(template); rememberLayout(true); renderSplit(); } } });
    const end = h('button', { class: 'btn ghost sm', type: 'button', data: { v: 'end' },
      attrs: { 'data-tip': t('분할 끝내기 · 이 패널만 보기') }, disabled: !!pendingWinIds || detaching,
      on: { click: async () => { if (await setMonitors([S.activeMid]) && S.pop === 'split') closeSplitEditor(); } } },
    [TD.icon('window-close', true), t('분할 종료')]);
    const done = h('button', { class: 'btn sm', type: 'button', data: { v: 'done' },
      attrs: { 'aria-keyshortcuts': 'Enter' }, on: { click: closeSplitEditor } },
    [t('완료'), h('kbd', { text: 'Enter', attrs: { 'aria-hidden': 'true' } })]);
    updateChoices(box, [
      h('div', { class: 'split-heading' }, [h('strong', { text: t('배치 변경') }),
        ...(isSplit() ? [resetSize] : []), TD.ib('close', t('닫기'), closeSplitEditor)]),
      h('div', { class: 'split-options' }, choices),
      h('div', { class: 'split-line' }, [h('span', { text: t('분할에 넣을 모니터') }), h('div', { class: 'split-slots' }, slots)]),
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
    if (pendingWinIds || detaching || S.ended || S.reconnecting || awaitsModeAnswer(mid => mid === transfer.source)) return;
    setPop(null);
    detaching = true;
    invalidateWindowRead();
    renderSeg();
    try {
      await releaseAll();
      const open = await ipc.transferWindowMonitors(sessionId, S.winIds, transfer);
      if (S.ended) return;
      if (Array.isArray(open)) S.openIds = open;
      if (transfer.kind === 'separate') {
        layoutPanes([transfer.replacement]);
        rememberLayout(true);
        } else if (transfer.kind === 'replace') {
          TD.layout.replace(S.info.peerId, mons(), transfer.source, transfer.replacement);
          if (inWin(transfer.source)) {
            const ids = S.winIds.map(id => id === transfer.source ? transfer.replacement : id);
            if (S.activeMid === transfer.source) S.activeMid = transfer.replacement;
            layoutPanes(ids);
          }
        rememberLayout(true);
      } else if (transfer.kind === 'join') {
        preserveSavedLayout = false;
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
    if (awaitsModeAnswer(id => id === mid)) return;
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
      rememberLayout(true); setTitle();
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
        rememberLayout(true);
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
  const PAUSED_HINT = '상대가 화면 공유를 일시 중지한 동안에는 사용할 수 없습니다';
  const sessionBlockKey = () => !S.info || S.ended ? '연결이 끝났습니다' :
    S.reconnecting ? '재연결 중' : S.privacyPaused ? PAUSED_HINT : '';
  const sessionBlock = () => t(sessionBlockKey());
  const canTransfer = () => sessionReady() && S.info.activeDesktop === 'default';
  const transferHint = (fallback) => sessionBlock() || t(S.display === 'ready' && !canTransfer()
    ? '보안 화면에서는 파일과 클립보드 전송이 일시 중지됩니다' : fallback);
  function syncChipTip() {
    const i = S.info;
    if (!i) return;
    const m = monById(S.activeMid);
    const nm = peerTitle() !== TD.safeDisplay(i.peerName) ? peerTitle() + ' (' + TD.safeDisplay(i.peerName) + ')' : TD.safeDisplay(i.peerName);
    const monInfo = m ? TD.safeDisplay(m.name) + ' ' + m.width + '×' + m.height : '';
    const codecInfo = S.activeCodec ? ' · ' + S.activeCodec : '';
    $('#chip').dataset.tip = TD.safeDisplay(`${nm} · ${i.peerIp}\n${monInfo}${desktopLabel(i.activeDesktop) ? ' · ' + desktopLabel(i.activeDesktop) : ''}${codecInfo}`);
  }
  function renderToolbar() {
    const i = S.info; if (!i) return;
    picker.check();
    if (S.pop === 'custom') {
      $('.cp-find', cpop).disabled = !sessionUp();
      syncEdgeSnapSwitch();
    }
    renderMoveButton();
    const sas = hasCap('desktopState') || hasCap('sendSas');
    const sasBlock = sessionBlock() || (
      S.display === 'desktopHeld' ? t('원격 PC에서 보안(UAC) 화면을 처리하고 있습니다') :
      !sas ? t('Ctrl+Alt+Del · 이 PC 미지원') : i.viewOnly ? t('Ctrl+Alt+Del · 보기 전용') : '');
    setDisabled($('#b-sas'), !!sasBlock, sasBlock, 'Ctrl+Alt+Del');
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
    syncLoupeBtn();
    syncPingBtn();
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
  const chipName = $('#c-name'), chipDot = $('#c-dot'), chipMs = $('#c-ms'), fpsEl = $('#c-fps'), codecEl = $('#c-codec');
  function setText(el, value) { const safe = TD.safeDisplay(value); if (el.textContent !== safe) el.textContent = safe; }
  // Reuse the chip timer. No network process or IPC while both displays are hidden.
  const qualityStatus = $('#effective-quality');
  let metricsRead = null, metrics = null;
  function renderEffectiveQuality() {
    if (S.pop !== 'q') return;
    qualityStatus.hidden = S.info?.quality !== 'auto' || !sessionReady();
    if (qualityStatus.hidden) return;
    const profile = metrics?.effectiveQuality;
    const label = profile === 'auto' ? '자동' : profile === 'lowBandwidth' ? '저대역' : profile === 'sharpText' ? '선명' : '균형';
    qualityStatus.setAttribute('aria-label', t('적용 중인 화질'));
    setText(qualityStatus, metrics?.rttMs == null ? t('지연 측정 중')
      : t('현재 {profile} · 최대 {fps}fps', { profile: t(label), fps: metrics.effectiveFps }));
  }
  function clearMetrics() {
    metricsRead = null;
    if (!metrics) return;
    metrics = null;
    toolbarTools.updateMetrics(null);
    renderEffectiveQuality();
  }
  function metricsReady() {
    return sessionReady() && !awaitingSnapshot && !recoverySelection && S.winIds.includes(S.activeMid);
  }
  function sameView(read) {
    return read.monitor === S.activeMid && read.quality === S.info.quality && read.viewOnly === S.info.viewOnly &&
      read.desktop === S.info.activeDesktop && read.generation === S.frameGen && read.epoch === S.epoch;
  }
  function readMetrics() {
    if (!metricsReady()) { clearMetrics(); return; }
    const now = performance.now(), monitor = S.activeMid;
    if (metricsRead) {
      const r = metricsRead;
      if (!sameView(r)) clearMetrics();
      else if (now - r.start < (r.pending ? 5000 : 1500)) return;
      else if (r.pending) clearMetrics();
    }
    const read = metricsRead = { monitor, quality: S.info.quality, viewOnly: S.info.viewOnly, desktop: S.info.activeDesktop,
      generation: S.frameGen, epoch: S.epoch, start: now, pending: true };
    const finish = (dto) => {
      if (metricsRead !== read) return;
      read.pending = false;
      if (document.hidden || !metricsReady() || !sameView(read) || performance.now() - read.start >= 5000) {
        clearMetrics();
        return;
      }
      metrics = dto;
      toolbarTools.updateMetrics(dto);
      renderEffectiveQuality();
      renderChip();
    };
    ipc.getViewerMetrics(sessionId, monitor).then(finish, () => finish(null));
  }
  function renderChip() {
    if (document.hidden || (!OV.open && perfPanel.hidden)) { clearMetrics(); return; }
    readMetrics();
    const i = S.info;
    if (OV.open) {
      setText(chipName, i ? peerTitle() : t('연결 중'));
      const dot = 'dot ' + (S.ended ? 'err' : S.reconnecting ? 'warn' : metrics?.rttMs != null ? 'ok' : '');
      if (chipDot.className !== dot) chipDot.className = dot;
    }
    setText(chipMs, S.ended ? t('종료') : S.reconnecting ? t('재연결 중') : metrics?.rttMs != null ? metrics.rttMs + 'ms' : '—');
    const idle = !S.ended && !S.reconnecting && !S.privacyPaused && S.gotFrame && performance.now() - S.lastFrameAt > IDLE_MS;
    const uac = i?.activeDesktop === 'winlogon' && canInput();
    fpsEl.classList.toggle('uac', uac);
    fpsEl.classList.toggle('idle', idle && !uac);
    setText(fpsEl, S.ended || S.reconnecting ? '' : S.privacyPaused ? t('일시 중지') : S.display === 'desktopHeld' ? t('보안 화면') : S.display === 'waitingDisplay' ? t('화면 없음') : i && i.activeDesktop === 'winlogon' ? (uac ? t('UAC 제어') : t('잠금')) : idle ? t('대기') : fpsNow() + 'fps');
    const showCodec = !S.ended && !S.reconnecting && !S.privacyPaused && S.display === 'ready' && !!S.activeCodec;
    if (codecEl) setText(codecEl, showCodec ? S.activeCodec : '');
    const tip = uac ? t('UAC 보안 화면 제어') : t('화면이 바뀔 때만 새로 보냅니다 · ‘대기’는 정상입니다');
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
    const opt = qualityOption(q);
    if (!opt || !sessionUp()) return;
    const peer = qualityPeer(), generation = S.frameGen;
    const current = () => sessionUp() && S.frameGen === generation && qualityPeer() === peer &&
      (!S.info.sessionId || S.info.sessionId === sessionId);
    // Serialize user choices so a slow command cannot land after a newer one.
    const apply = async () => {
      if (!current()) return;
      const before = S.info.quality;
      try {
        await ipc.sendSessionControl(sessionId, { kind: 'setQuality', profile: q, targetFps: opt.fps });
      } catch (error) {
        if (current()) TD.toast(ipc.errText(error), 'err', { key: 'ctl:setQuality' });
        return;
      }
      // Under a cross-window lock a different profile can only be an older
      // notification, not a later selection. Unlocked WebViews need the guard.
      if (!current() || (!navigator.locks && S.info.quality !== before && S.info.quality !== q)) return;
      S.info.quality = q;
      S.info.targetFps = opt.fps;
      // Check opt-in at completion, including changes from another viewer window.
      const saved = savedQuality(peer, $('#remember-peer-quality').getAttribute('aria-checked') === 'true');
      if (saved !== undefined && saved !== q) saveQuality(peer, q);
      renderChip();
      renderToolbar();
      TD.toast(t('화질') + ' · ' + t(opt.tip), 'info', { key: 'ctl:setQuality' });
    };
    // Separate windows of one session send commands to the same stream.
    if (navigator.locks) return navigator.locks.request('td.quality.' + sessionId, apply);
    qualityQueue = qualityQueue.then(apply, apply);
    return qualityQueue;
  }
  let codecFallbackPending = null, codecFailureGeneration = 0;
  let hevcAsked = false; // 호스트는 코덱 요청에 답하지 않고 거절할 수도 있다. HEVC 영상을 받아야 바뀐 것이다.
  const codecToast = (label) => TD.toast(t('코덱') + ' · ' + label, 'info', { key: 'ctl:setVideoCodec' });
  function setHevcLock(locked) {
    S.hevcFallbackLocked = locked;
    if (!locked) S.codecFallbackFailed = false;
    if (locked) {
      hevcAsked = false;
      codecFailureGeneration++;
      S.codecPref = 'h264';
      if (S.activeCodec === 'HEVC') S.activeCodec = null;
    }
    for (const pane of panes.values()) {
      if (locked) {
        if (pane.activeCodec === 'HEVC') pane.activeCodec = null;
        if (pane.videoHealth?.hevc) pane.videoHealth.hevc.failed = true;
        pane.video?.lockHevcFallback?.();
      } else {
        if (pane.videoHealth?.hevc) {
          pane.videoHealth.hevc.failed = false;
          pane.videoHealth.hevc.decodeErrors = 0;
          pane.videoHealth.hevc.goodOutputs = 0;
        }
        pane.video?.unlockHevcFallback?.();
      }
    }
  }
  function syncCodecState(info) {
    if (!info) return;
    const previous = S.codecPref, locked = S.hevcFallbackLocked;
    if (info.hevcLocked === true && !locked) setHevcLock(true);
    // Another window may have explicitly retried. Never unlock on a partial
    // snapshot, a resume replay of H.264 or an event predating our feedback.
    if (locked && !codecFallbackPending && info.hevcLocked === false && hasCap('videoHevc')
        && ['auto', 'hevc'].includes(info.videoCodecPreference)) setHevcLock(false);
    if (!S.hevcFallbackLocked && CODEC_PREFS.some((c) => c.value === info.videoCodecPreference)) {
      S.codecPref = info.videoCodecPreference;
    }
    if ((previous !== S.codecPref || locked !== S.hevcFallbackLocked) && S.pop === 'q') renderPop();
  }
  function wireFailedCodec(raw) {
    if (raw === 'hevcAnnexB' || raw === 'h264AnnexB') return raw;
    return raw === TD.frame?.CODEC?.H264 ? 'h264AnnexB' : 'hevcAnnexB';
  }
  function wireFailReason(reason, error) {
    if (reason === 'unsupported' || reason === 'decodeError' || reason === 'hardwareUnavailable' || reason === 'resourceExhausted' || reason === 'timeout') {
      return reason;
    }
    const name = error && typeof error.name === 'string' ? error.name : '';
    if (name === 'QuotaExceededError') return 'resourceExhausted';
    if (name === 'NotSupportedError') return 'unsupported';
    if (reason === 'configure_failed') return 'hardwareUnavailable';
    return 'decodeError';
  }
  async function setVideoCodec(pref) {
    // A quick retry must follow both the feedback and the H.264 preference.
    if (codecFallbackPending) await codecFallbackPending;
    if (!hasCap('videoHevc') || S.ended || S.reconnecting) return;
    const opt = CODEC_PREFS.find((x) => x.value === pref);
    const again = S.codecFallbackFailed && pref === 'h264'; // 호스트에 닿지 못한 H.264 전환을 다시 요청
    if (!opt || (S.codecPref === pref && !again)) return;
    const retry = S.hevcFallbackLocked && pref !== 'h264';
    const generation = codecFailureGeneration;
    try {
      await ipc.setVideoCodec(sessionId, pref);
      if (again) codecFallbackFailed(false);
      // Another pane may already have failed on the newly requested codec.
      if (!S.info || S.ended || S.reconnecting || codecFallbackPending || generation !== codecFailureGeneration) return;
      S.info.videoCodecPreference = pref;
      if (retry) S.info.hevcLocked = false;
      syncCodecState(S.info);
      if (retry || again) requestKey(true);
      hevcAsked = pref === 'hevc' && S.activeCodec !== 'HEVC';
      if (hevcAsked) TD.toast(t('HEVC 전환을 요청했습니다 · 상대 PC가 HEVC를 보낼 수 있을 때만 바뀝니다'), 'info', { key: 'ctl:setVideoCodec' });
      else codecToast(opt.value === 'auto' ? t(opt.label) : opt.label);
    } catch (e) {
      if (again && !S.ended && !S.reconnecting) codecFallbackFailed(true);
      else TD.toast(ipc.errText(e), 'err', { key: 'ctl:setVideoCodec' });
    }
  }
  function codecFallbackFailed(failed) {
    S.codecFallbackFailed = failed;
    if (failed) TD.toast(t(H264_REFUSED), 'err', { key: 'codec-fallback', action: { label: t('다시 시도'), run: () => setVideoCodec('h264') } });
    if (S.pop === 'q') renderPop();
  }
  function handleHevcFallback(pane, detail) {
    const first = !S.hevcFallbackLocked;
    setHevcLock(true);
    if (S.info) S.info.hevcLocked = true;
    renderChip();
    syncChipTip();
    if (S.pop === 'q') renderPop();
    if (!S.ended && !S.reconnecting) {
      const switched = () => TD.toast(t(detail?.reason === 'configure_failed'
        ? 'HEVC 하드웨어 디코딩을 사용할 수 없어 H.264로 전환했습니다' : HEVC_RETRY), 'warn', { key: 'codec-fallback' });
      if (first && !hasCap('videoHevc')) switched();
      if (hasCap('videoHevc')) {
        const monitorId = Number.isInteger(pane?.mid) ? pane.mid : (Number.isInteger(S.activeMid) ? S.activeMid : 0);
        const failedCodec = wireFailedCodec(detail?.failedCodec);
        const reason = wireFailReason(detail?.reason, detail?.error);
        const lastGoodSeq = Number.isSafeInteger(pane?.lastGoodSeq) && pane.lastGoodSeq >= 0 ? pane.lastGoodSeq : 0;
        const report = ipc.reportVideoCodecFallback(sessionId, monitorId, failedCodec, reason, lastGoodSeq);
        if (first) {
          // 둘 중 하나라도 호스트가 받아야 H.264로 바뀜 → 결과를 확인한 뒤 알림
          codecFallbackPending = Promise.allSettled([report, ipc.setVideoCodec(sessionId, 'h264')])
            .then((results) => {
              if (!S.hevcFallbackLocked || S.ended || S.reconnecting) return;
              if (results.some((r) => r.status === 'fulfilled')) switched();
              else codecFallbackFailed(true);
            })
            .finally(() => { codecFallbackPending = null; });
        } else report.then(() => { if (S.codecFallbackFailed) codecFallbackFailed(false); }, () => {});
      }
      if (first) requestKey(true);
    }
  }
  function syncActualSize(p) {
    if (!p) return;
    if (S.scale !== 'actual') {
      p.canvas.style.removeProperty('--rc-w');
      p.canvas.style.removeProperty('--rc-h');
      if (!p.canvas.style.length) p.canvas.removeAttribute('style');
      return;
    }
    // Keep the scrollable CSS box while the backing surface is released.
    if (!p.canvas.width || !p.canvas.height) return;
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
    if (S.scale === 'actual') syncAllActualSizes();
    invalidateRects();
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
  let modeRev = 0; // session-state 가 조작/보기 전용 상태를 알려올 때마다 증가
  $('#b-mode').addEventListener('click', async () => {
    if (!S.info || S.ended || modeBusy) return;
    const next = !S.info.viewOnly;
    modeBusy = true;
    const btn = $('#b-mode');
    btn.setAttribute('aria-busy', 'true');
    try {
      if (next) await releaseAll();
      if (!S.info || S.ended) return;
      const rev = modeRev;
      if (await control({ kind: 'setViewOnly', viewOnly: next }) && S.info && !S.ended) {
        // 응답보다 먼저 온 session-state(예: 호스트의 제어 거절)가 더 최신 → 늦은 응답으로 덮어쓰지 않음
        if (rev === modeRev) {
          if (next && !S.info.viewOnly) invalidateInput(); // 응답을 기다리는 동안 새로 눌린 키도 폐기
          S.info.viewOnly = next;
        }
        applyMode(); renderToolbar();
        if (S.info.viewOnly === next) TD.toast(next ? t('보기 전용') : t('조작 모드'), 'info', { key: 'ctl:setViewOnly' });
      }
    } finally {
      modeBusy = false;
      btn.removeAttribute('aria-busy');
    }
  });
  $('#b-full').addEventListener('click', async () => {
    const on = !(await ipc.win.isFullscreen());
    try { await ipc.win.setFullscreen(on); } catch (e) {
      syncFullscreen(await ipc.win.isFullscreen());
      TD.toast(t(on ? '전체화면으로 바꾸지 못했습니다' : '전체화면을 끝내지 못했습니다'), 'err', { key: 'fullscreen' });
      return;
    }
    syncFullscreen(on);
  });
  function syncFullscreen(on = S.fullscreen) {
    S.fullscreen = !!on;
    scheduleTags();
    const b = $('#b-full');
    const label = t(S.fullscreen ? '전체화면 끝내기' : '전체화면');
    b.setAttribute('aria-pressed', String(S.fullscreen));
    TD.setIcon(b, S.fullscreen ? 'fullscreen-exit' : 'fullscreen');
    b.setAttribute('aria-label', label);
    b.dataset.tip = label;
  }
  document.addEventListener('fullscreenchange', () => syncFullscreen(!!document.fullscreenElement));
  $('#b-disc').addEventListener('click', disconnect);
  function applyMode() {
    const viewOnly = !!(S.info && S.info.viewOnly);
    stage.classList.toggle('view-only', viewOnly);
    if (viewOnly) clearAllHostCursors();
  }

  const leftSpec = () => ({ title: t('연결을 끊었습니다'), actions: [closeBtn] });
  const LEAVE_MS = 6000; // The answer normally comes at once. After this the window can be closed without it.
  const RELEASE_MS = 1000;
  let leaveTimer = 0, leaveNote = null;
  const leavingNow = () => S.leaving && !S.ended;
  // The user was told that it takes long, or has already closed a window that is still there.
  const mayClose = () => S.leaveLate || S.closing;
  /* The wait is over: the answer came, the connection ended by itself or the window closes. */
  function endLeaveWait() {
    clearTimeout(leaveTimer);
    leaveNote?.close();
    leaveNote = null;
    S.leaveLate = false;
  }
  async function disconnect() {
    if (S.ended || S.leaveLate || S.closing) { closeWindow(); return; }
    if (S.leaving) return;
    // The session event can arrive before the command returns.
    S.leaving = true;
    if (S.pop === 'clip') setPop(null);
    leaveTimer = setTimeout(() => {
      S.leaveLate = true;
      leaveNote = TD.toast(t('연결 끊기가 끝나지 않았습니다 · 창을 닫아도 연결이 남아 있을 수 있으니 PC 목록에서 확인하세요'), 'warn',
        { key: 'disconnect-late', ms: 3600000, action: { label: t('창 닫기'), run: closeWindow } });
    }, LEAVE_MS);
    // Input that is stuck must not hold back the request.
    await Promise.race([releaseAll(), new Promise(done => setTimeout(done, RELEASE_MS))]);
    try { await ipc.disconnectSession(sessionId); endLeaveWait(); } catch (e) {
      if (S.closing) return; // The user did not wait for the answer.
      endLeaveWait();
      if (!S.ended && !ipc.sessionGone(e)) {
        // The remote PC is still connected: keep the window and its button.
        S.leaving = false;
        renderToolbar();
        TD.toast(t('연결을 끊지 못했습니다') + ' · ' + ipc.errText(e), 'err', { key: 'disconnect' });
        return;
      }
    }
    ended(leftSpec);
    closeWindow();
  }
  async function closeWindow() {
    S.closing = true;
    endLeaveWait();
    // A backend that does not answer must not keep the window open.
    try { await Promise.race([ipc.closeViewerWindow(sessionId, S.activeMid), new Promise(done => setTimeout(done, 2000))]); } catch (e) { /* 폴백 */ }
    ipc.win.close();
  }
  /* connect_peer 는 런처 전용 → 런처에 요청을 넘기고(localStorage) 이 창은 닫음 */
  function reconnect() {
    if (!S.info) { closeWindow(); return; }
    const reason = S.info.reconnectReason;
    const pinRequired = reason === 'auth.pinRequired';
    // Not auth.dataUnavailable: a PIN, OTP or code could not be checked then, and the saved sign-in may still work.
    const reauthenticate = ['reconnect.hostBack', 'auth.rememberExpired', 'reconnect.declined', 'host.disabled', 'auth.noModes'].includes(reason);
    try { localStorage.setItem(RECONNECT_KEY, JSON.stringify({ peerId: S.info.peerId, sessionId, viewOnly: !!S.info.viewOnly, pinRequired, reauthenticate, reason, at: Date.now() })); } catch (e) {
      // 런처에 요청이 가지 않았으므로 창을 닫지 않음
      TD.toast(t('다시 연결을 요청하지 못했습니다 · PC 목록에서 연결하세요'), 'err', { key: 'reconnect' });
      return;
    }
    stats.reconnectRequested = true;
    closeWindow();
  }
  function ended(spec) {
    if (S.ended) return;
    S.ended = true;
    quick.closePalette();
    fileManager.remoteDisconnected();
    endLeaveWait();
    stopTimers();
    resetPaneActions();
    S.reconnecting = false;
    clearAllHostCursors();
    invalidateInput();
    for (const p of panes.values()) if (p.video) { p.video.close(); p.video = null; }
    S.activeCodec = null;
    S.keyAsked.clear();
    setPop(null);
    hideConfirm();
    clearTimeout(curtainNote); curtainNote = 0;
    S.curtain.active = false; S.curtain.busy = false;
    S.pingMode = false; stage.classList.remove('ping-mode');
    hidePingRing();
    loupeCtrl?.hide();
    renderToolbar();
    renderChip();
    card(spec);
  }
  const lostSpec = () => {
    if (S.leaving) return leftSpec();
    const reason = S.info?.reconnectReason;
    const online = ['reconnect.hostBack', 'auth.pinRequired', 'auth.rememberExpired'].includes(reason);
    return {
      title: t(online ? '상대 PC가 다시 온라인 상태입니다' : '원격 연결이 끊어졌습니다'),
      sub: t(Object.hasOwn(TD.i18n.CODES, reason) ? TD.i18n.CODES[reason] : '네트워크가 돌아오지 않았거나 상대 PC가 연결을 끝냈습니다'),
      dim: true, actions: [againBtn, closeBtn],
    };
  };
  const reconnectSpec = () => {
    const n = S.info.reconnectAttempt || 1, max = S.info.reconnectMax;
    return {
      title: t('다시 연결 중…'),
      sub: max >= n ? t('연결 시도 {n}/{max} · 최대 2분', { n, max }) : t('연결 시도 {n}회', { n }),
      spin: true, dim: true, cls: 'reconnect', actions: [discBtn, closeBtn],
    };
  };

  /* ---------- #9 재연결 유예 ---------- */
  function onSessionState(next, fromRefresh = false) {
    if (next.state === 'reconnecting') {
      const first = !S.reconnecting;
      S.info.reconnectAttempt = next.reconnectAttempt;
      S.info.reconnectMax = next.reconnectMax;
      S.info.reconnectReason = null;
      S.reconnecting = true;
      clearAllHostCursors();
      startReconnectWatch();
      if (first) {
        quick.closePalette();
        fileManager.remoteDisconnected();
        recoverySelection = {
          ...TD.layout.snapshot(mons(), [S.activeMid]), inventory: TD.layout.inventory(mons()),
          openCount: S.openIds.length, zoomed: isZen(),
        };
        invalidateInput(); invalidateWindowRead(); setPop(null); resetPaneActions();
        dropShieldsForReconnect();
        hidePingRing();
        loupeCtrl?.hide();
        S.frameGen++;
        S.gotFrame = false;
        S.activeCodec = null;
        for (const p of panes.values()) clearPane(p);
        stage.classList.add('waiting');
        renderToolbar();
      }
      // Keep the cancel buttons and their keyboard focus across retries.
      if (first || S.cardSpec !== reconnectSpec) card(reconnectSpec);
      else setText($('#card-sub'), reconnectSpec().sub);
      renderChip();
    } else if (next.state === 'connected') {
      stopReconnectWatch();
      if (!S.reconnecting) return;
      S.reconnecting = false;
      // Dismiss the reconnect overlay first so auxiliary UI errors cannot leave it stuck.
      if (S.display !== 'ready' || S.privacyPaused) applyDisplay(); else if (S.gotFrame) card(null); else waitCard();
      if (!fromRefresh) refreshWindowSet();
      try {
        renderToolbar(); fileManager.sync();
        quick.reload();
      } catch (e) {
        if (!S.ended) console.warn('reconnect-sync', TD.i18n.code(ipc.rawErr(e)) || 'error');
      }
      // Clear any already delivered presses before accepting input on the recovered connection.
      releaseAll();
      requestKey(true);
      for (const p of panes.values()) pullFrame(p);
      renderChip();
      if (!S.leaving) TD.toast(t('연결이 복구되었습니다'), 'ok', { key: 'recovered' });
    } else {
      stopReconnectWatch();
      S.info.reconnectReason = next.reconnectReason || null;
      ended(lostSpec);
    }
  }

  const canInput = () => sessionReady() && !S.info.viewOnly && !S.leaving && !awaitingSnapshot && !recoverySelection && S.controllable &&
    !S.uipi && S.gotFrame && !pendingWinIds && !detaching;
  function actionBlock() {
    if (!sessionUp()) return sessionBlockKey();
    if (S.info?.viewOnly) return '보기 전용';
    if (S.info?.activeDesktop !== 'default' || !canInput() || !activePane()?.gotFrame) return '지금은 빠른 액션을 실행할 수 없습니다';
    return hasCap('quickActionChord') ? '' : '이 PC는 빠른 액션을 지원하지 않습니다';
  }
  function moveBlock(id = S.activeMid) {
    if (!sessionUp()) return sessionBlock();
    if (S.info?.viewOnly) return t('보기 전용');
    if (mons().length < 2) return t('옮길 다른 모니터가 없습니다');
    if (!hasCap('moveWindow')) return t('상대 PC가 창 옮기기를 지원하지 않습니다. TailnetDesk를 업데이트한 뒤 다시 연결하세요');
    if (S.buttons.size || paneDrag || drag || toolbarTools.dragging() || detaching || pendingWinIds) return t('진행 중인 조작을 먼저 마치세요');
    if (S.info.activeDesktop !== 'default' || !canInput() || !panes.get(id)?.gotFrame) return t('지금은 창을 옮길 수 없습니다. 원격 제어 상태를 확인하세요');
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
      clearTimeout(S.move.timer);
      S.move.timer = null; S.move.queued = null;
      for (const key of [...S.pressed, ...mods.sent()]) sendKey(key, false);
      S.pressed.clear();
      mods.forget();
    },
    request(operation, current = () => true) {
      const generation = moveVersion();
      return queueInput(() => generation === moveVersion() &&
        (operation.kind !== 'inspect' || current()) && ipc.moveWindow(sessionId, operation));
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
    seg.setAttribute('aria-label', split ? t('분할에 넣을 모니터') : t('모니터 순환') + (key ? ' (' + key + ')' : ''));
    ariaShortcut(seg, key);
  }
  $('#b-move').addEventListener('click', () => showWindowMove());
  const toolbarTools = TD.viewerTools.create({
    toggle: toggleToolbar, open: () => OV.open, reveal: ovEnter, placed: scheduleTags, closePop: () => setPop(null), focus: focusCanvas,
    edgePositions: () => [monitorPosition, quick.position],
    swallow: e => K.swallow.add(resolveCode(e)),
    canDrag: () => !S.buttons.size && !paneDrag && !drag && !picker.active() && !TD.monitorMenu.active() && !TD.dialogOpen(),
    prepare() {
      clearTimeout(OV.t); OV.t = null; OV.leaveAt = 0;
      TD.tooltip.hide();
      if (S.pressed.size || mods.sent().length) releaseAll();
    },
  });
  const perfPanel = $('#perf-panel');
  chipMs.dataset.tip = t('연결 왕복 시간');
  // Search can open tools hidden by the user. Do not expose actions such as sending
  // secure keys, taking control, disconnecting or blanking the peer's screen here.
  const searchableTools = new Set(['split', 'popout', 'move', 'quality', 'displayMode', 'scale', 'loupe', 'clipboard', 'file', 'fullscreen']);
  function viewerCommands() {
    const commands = [];
    for (const [id, selector, icon, label] of ITEMS) {
      if (!searchableTools.has(id)) continue;
      const button = $(selector);
      if (button.disabled || button.getAttribute('aria-disabled') === 'true') continue;
      // A popover opens the toolbar itself. A direct command must not unfold it.
      commands.push({ id, label: t(label), icon, run: () => button.click() });
    }
    commands.push(
      { id: 'custom', label: t('툴바 편집'), icon: 'edit', run: () => setPop('custom') },
      { id: 'help', label: t('단축키'), icon: 'help', run: () => setPop('help') }
    );
    if (!copiedFiles && !sendingCopied && maySendCopied()) {
      commands.push({ id: 'copiedFiles', label: t('복사한 파일 보내기'), icon: 'file-send', run: reviewCopied });
    }
    if (isSplit() && !S.barBusy) {
      const fold = !S.barCollapsed;
      commands.push({ id: 'monitorBar', label: t(fold ? '모니터 바 접기' : '모니터 바 항상 표시'),
        icon: fold ? 'arrow-down' : 'pin', run: () => setBarCollapsed(fold) });
    }
    return commands;
  }
  const quick = TD.quick.create({
    viewerCommands, canSearch: sessionUp,
    onSearchClose() {
      OV.inside = ov.matches(':hover');
      ovRecheck();
    },
    clickOnly: () => S.clickOnly, retractMs: RETRACT_MS, sharedSettings: sharedRailSettings,
    peerName: peerTitle, moveBlock: () => moveBlock(), moveWindow: () => showWindowMove(),
    canReveal: canMoveBar, barInput,
    onMoveShortcut(display) {
      renderMoveButton(display || '');
      updateMonitorLabel($('#mseg'), isSplit());
      syncSnapBtn();
      toolbarTools.shortcut(quick.viewerKey('toolbar'));
      ariaShortcut($('#b-actions'), quick.viewerKey('dock'));
      ariaShortcut($('#b-disc'), quick.viewerKey('disconnect'));
      if (S.pop === 'help') shortcutEditor.open();
    },
    blocked: actionBlock, focusCanvas, closeTop: () => setPop(null),
    run(id, current) {
      // The host requires a clean key state. Preserve physically held Shift around the chord.
      const shifts = mods.sent();
      if (S.pressed.size || !shifts.every(isShift) || S.buttons.size) return false;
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
  function retireVideo(p, drop = true) {
    if (!p?.video) return;
    if (typeof p.video.retireForSwitch === 'function') p.video.retireForSwitch();
    else p.video.close();
    if (drop) p.video = null;
  }
  function clearPane(p) {
    clearHostCursor(p);
    if (document.hidden) {
      // Release the backing store without painting a full black frame first.
      p.canvas.width = 0;
      p.canvas.height = 0;
      p.rect = p.paneRect = null;
      p.drawnGen = null;
      p.lastRead = p.lastFrameAt = 0;
      p.needsBaseline = true;
    } else {
      p.ctx.fillStyle = '#000';
      p.ctx.fillRect(0, 0, p.canvas.width, p.canvas.height);
    }
    retireVideo(p, true);
    p.activeCodec = null;
    p.lastGoodSeq = 0;
    p.pendingVideoSeq = 0;
    p.probeGen = null;
    p.gotFrame = false;
    scheduleDragRegions();
    p.shownCodec = null;
    renderPaneCodecs();
    recovered(p); // Earlier failures say nothing about what comes next.
    p.el.classList.add('waiting');
  }
  const heldSpec = () => ({
    title: t('연결 유지 중'), sub: t('원격 PC에서 보안(UAC) 화면을 처리하고 있습니다'),
    hint: t('처리가 끝나면 화면이 자동으로 돌아옵니다. 그동안 입력, 클립보드, 파일 전송은 멈춥니다.'),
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
    class: 'btn dlg primary', type: 'button', id: 'nd-add', disabled: !!S.vddBusy,
    attrs: { 'aria-busy': S.vddBusy ? 'true' : null }, text: S.vddBusy === 'remove' ? t('가상 모니터 제거 중…') : S.vddBusy ? t('추가 중…') : t('가상 모니터 추가'),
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
    title: t('상대가 화면 공유를 일시 중지했습니다'),
    sub: t('연결은 유지되고 있습니다 · 상대가 다시 시작하면 화면이 자동으로 돌아옵니다'),
    hint: t('그동안 화면, 입력, 클립보드, 파일 전송은 모두 멈춥니다'),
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
    let epochChanged = false;
    if (Number.isFinite(x.epoch)) {
      if (x.epoch < S.epoch) return;
      epochChanged = x.epoch !== S.epoch;
      S.epoch = x.epoch;
    }
    const wasUipi = S.uipi;
    if (typeof x.uipi === 'boolean') {
      S.uipi = x.uipi;
      if (S.uipi && !wasUipi && !S.ended) TD.toast(t('관리자 권한으로 실행된 창이라 원격으로 조작할 수 없습니다 · 상대 PC에서 직접 조작하세요'), 'warn', { key: 'uipi', ms: 8000 });
    }
    const next = DISPLAY.has(ds) ? ds : 'ready';
    if (epochChanged || next !== 'ready') clearAllHostCursors();
    const desktop = S.info?.activeDesktop;
    const boundary = next !== S.display || (S.desktop !== null && desktop !== S.desktop);
    if (epochChanged && !boundary && S.desktop !== null && sessionReady()) {
      // Keep the last picture visible, but fence in-flight polls, tile decodes and queued video output.
      S.frameGen++;
      for (const p of panes.values()) {
        retireVideo(p, false);
        p.needsBaseline = true;
      }
      requestKey(true);
      wakeWatchdogFast();
    }
    const wasControllable = S.controllable;
    if (typeof x.controllable === 'boolean') S.controllable = x.controllable;
    else if (boundary || S.info?.viewOnly) S.controllable = true;
    // Permission can change without a new frame. Withdraw a revoked target
    // now; on recovery publish only panes painted in the current generation.
    if ((S.uipi || !S.controllable) && regionsPublished) {
      cancelAnimationFrame(regionsFrame);
      publishDragRegions();
    } else if (epochChanged || wasUipi !== S.uipi || wasControllable !== S.controllable) {
      scheduleDragRegions();
    }
    S.desktop = desktop;
    if (!boundary) {
      picker.check();
      if (S.pop === 'clip' && (epochChanged || wasControllable !== S.controllable)) renderClip();
      renderMoveButton();
      // A brief UIPI block must retire queued clicks even if access returns before IPC drains.
      if ((wasControllable && !S.controllable) || (!wasUipi && S.uipi)) releaseAll();
      if (next !== 'ready') applyDisplay();
      renderVddBtns(); renderChip();
      return;
    }
    // Do not carry pending input, local controls or decoded frames across desktops.
    resetPaneActions();
    S.display = next;
    stats.display = next;
    S.frameGen += 1;
    S.gotFrame = false;
    S.activeCodec = null;
    releaseAll();
    if (next !== 'ready') {
      hidePingRing();
      loupeCtrl?.hide();
    }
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
    if (!S.info.viewOnly && info.viewOnly === true) invalidateInput(); // 병합 전에 판정 (session-state 와 같은 규칙)
    S.info = Object.assign({}, S.info, info, { activeMonitorId: S.activeMid });
    syncCodecState(S.info);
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
  const canFile = () => canTransfer() && !S.info.viewOnly && hasCap('fileTransfer');
  function remoteFileBlock(capability, viewOnly, outdated) {
    if (!sessionUp() || S.display === 'waitingDisplay') return transferHint('파일 보내기 · 원격 화면 대기 중');
    if (S.info.viewOnly) return t(viewOnly);
    if (!canFile()) return t('원격 PC가 잠금/보안 화면입니다');
    return hasCap(capability) ? '' : t(outdated);
  }
  const fileManager = TD.fileManager.create({
    focusCanvas, onTransfer: toolbarTools.setTransfer, showTransfer: canTransfer,
    sessionId, acceptsDrops, fmtSize, peerName: peerTitle,
    canRequest: () => hasCap('hostFilePicker'),
    canFile,
    sendBlock: () => sessionBlock() || (S.info?.viewOnly ? t('파일 보내기 · 보기 전용') :
      !canTransfer() ? transferHint('파일 보내기 · 원격 화면 대기 중') : t('파일 보내기 · 이 PC 미지원')),
    canRemoteReveal: () => canFile() && hasCap('remoteFileReveal'),
    revealBlock: () => remoteFileBlock('remoteFileReveal', '보기 전용에서는 원격 폴더를 열 수 없습니다', '원격 PC 폴더 열기 · 상대 PC 앱을 업데이트하세요'),
    canHandOff: () => canFile() && hasCap('remoteFileHandoff'),
    handOffBlock: () => remoteFileBlock('remoteFileHandoff', '보기 전용에서는 사용할 수 없습니다', '상대 PC의 앱을 업데이트하세요'),
    releaseInput: releaseAll,
    dropTarget: (x, y) => {
      const under = document.elementFromPoint(x, y);
      const p = under && [...panes.values()].find(pane => pane.el.contains(under));
      if (!p?.gotFrame || !canInput()) return null;
      const n = norm({ clientX: x, clientY: y }, p);
      return n.inside ? { pane: p.el, mid: p.mid, x: Math.round(n.x * 10000), y: Math.round(n.y * 10000) } : null;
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
      const r = newestPrefs(await ipc.setMagneticSnap(next));
      if (r && typeof r.magneticSnap === 'boolean') S.snap = r.magneticSnap;
      TD.toast(S.snap ? t('자석 모드 켜짐') : t('자석 모드 꺼짐'), 'ok', { key: 'snap' });
    } catch (e) { S.snap = S.prefsSnapshot?.magneticSnap ?? prev; TD.toast(t('자석 모드를 바꾸지 못했습니다') + ' · ' + ipc.errText(e), 'err', { key: 'snap' }); }
    S.snapBusy = false; syncSnapBtn();
  });
  $('#b-vadd').addEventListener('click', togglePop('vdd'));

  /* ---------- v1.3 Feature ① 4K 확대 렌즈 & Feature ③ 3초 고스트 포인터 ---------- */
  const pingRingEl = h('div', { class: 'td-ping-ring', hidden: true, attrs: { 'aria-hidden': 'true' } });
  stage.append(pingRingEl);
  let pingRingRule = null;
  function findPingRingRule() {
    if (pingRingRule) return pingRingRule;
    for (const sheet of Array.from(document.styleSheets || [])) {
      try {
        for (const rule of Array.from(sheet.cssRules || [])) {
          if (rule && rule.selectorText === '.td-ping-ring') { pingRingRule = rule; return rule; }
        }
      } catch { /* cross-origin sheet */ }
    }
    return null;
  }
  function hidePingRing() {
    clearTimeout(pingRingTimer);
    pingRingTimer = 0;
    pingRingEl.hidden = true;
    pingRingEl.classList.remove('active');
  }
  function showPingRing(clientX, clientY) {
    const sr = stage.getBoundingClientRect();
    const x = Math.round(clientX - sr.left);
    const y = Math.round(clientY - sr.top);
    const rule = findPingRingRule();
    if (rule && rule.style) {
      rule.style.setProperty('--ping-x', x + 'px');
      rule.style.setProperty('--ping-y', y + 'px');
    }
    clearTimeout(pingRingTimer);
    pingRingEl.hidden = false;
    pingRingEl.classList.remove('active');
    void pingRingEl.offsetWidth;
    pingRingEl.classList.add('active');
    pingRingTimer = setTimeout(hidePingRing, 3000);
  }
  const hostAllowsPing = () => (typeof S.info?.ghostPointerEnabled === 'boolean' ? S.info.ghostPointerEnabled : !ipc.isTauri);
  const canPointerPing = () => sessionReady() && hostAllowsPing();
  function syncPingBtn() {
    const b = $('#b-ping');
    if (!b) return;
    const allowed = hostAllowsPing();
    const blocked = !canPointerPing();
    if (blocked && S.pingMode) { S.pingMode = false; stage.classList.remove('ping-mode'); }
    b.setAttribute('aria-pressed', String(S.pingMode));
    b.setAttribute('aria-label', t('포인터 표시'));
    const reason = !allowed ? t('상대 PC에서 포인터 표시를 허용하지 않았습니다') : t('포인터 표시');
    setDisabled(b, blocked, reason, S.pingMode ? t('포인터 표시 켜짐 · 화면을 클릭해 위치를 가리키세요') : t('포인터 표시 · 클릭해서 상대 화면에 3초 포인터 표시'));
  }
  $('#b-ping')?.addEventListener('click', guardDisabled($('#b-ping'), () => {
    S.pingMode = !S.pingMode;
    stage.classList.toggle('ping-mode', S.pingMode);
    syncPingBtn();
    TD.toast(S.pingMode ? t('포인터 표시 켜짐 · 화면을 클릭해 위치를 가리키세요') : t('포인터 표시 꺼짐'), 'info', { key: 'pointer-ping' });
  }));

  const loupeBlocked = () => !sessionReady() || !S.gotFrame || !!S.pop || !!paneDrag || !!drag || picker.active() || TD.monitorMenu.active() || TD.dialogOpen();
  const loupeTopInset = () => {
    if (!OV.open) return 16;
    const r = tb.getBoundingClientRect();
    return r && r.height && r.top < 120 ? Math.max(16, Math.round(r.bottom + 8)) : 16;
  };
  let loupeSaving = false;
  let loupeChosen = {}; // what was changed here and is not stored yet: news from other windows does not replace it
  function persistLoupePrefs(next) {
    const before = S.loupePrefs;
    S.loupePrefs = TD.loupe ? TD.loupe.normalizePrefs(next) : next;
    for (const key of ['shape', 'size', 'zoom']) if (S.loupePrefs[key] !== before[key]) loupeChosen[key] = S.loupePrefs[key];
    clearTimeout(loupeSaveTimer);
    loupeSaveTimer = setTimeout(() => { loupeSaveTimer = 0; void saveLoupePrefs(); }, 320);
  }
  /* One save at a time. The next one is made from the answer to the one before, so no older lens is stored over a newer one. */
  async function saveLoupePrefs() {
    if (loupeSaving) return;
    loupeSaving = true;
    while (!loupeSaveTimer && Object.keys(loupeChosen).length) {
      const sent = { ...loupeChosen };
      const newer = () => loupeSaveTimer || Object.keys(loupeChosen).some((key) => loupeChosen[key] !== sent[key]);
      try {
        if (!S.prefsSnapshot) await applyPrefs(); // they could not be read when the window opened
        if (!S.prefsSnapshot) throw new Error('settings not read');
        const saved = await ipc.updateUiPreferences(Object.assign({}, S.prefsSnapshot, {
          loupeShape: S.loupePrefs.shape,
          loupeSize: S.loupePrefs.size,
          loupeZoom: S.loupePrefs.zoom,
        }));
        newestPrefs(saved);
      } catch (e) {
        if (newer()) continue; // The next save has this choice in it too.
        TD.toast(ipc.errText(e, '설정을 저장하지 못했습니다'), 'err', { key: 'loupe' });
      }
      // Show what is stored, but not over a newer choice.
      for (const key of Object.keys(sent)) if (loupeChosen[key] === sent[key]) delete loupeChosen[key];
      adoptLoupePrefs(S.prefsSnapshot || {});
      syncLoupeBtn();
    }
    loupeSaving = false;
  }
  function adoptLoupePrefs(p) {
    if (!TD.loupe) return;
    S.loupePrefs = TD.loupe.normalizePrefs({ shape: p.loupeShape, size: p.loupeSize, zoom: p.loupeZoom, ...loupeChosen });
    loupeCtrl?.sync();
  }
  const loupeCtrl = TD.loupe ? TD.loupe.createController({
    stage,
    getActiveCanvas: (x, y) => {
      const toTarget = (p) => {
        if (!p || !p.gotFrame) return null;
        const r = p.rect || contentRect(p);
        const hasRect = !!(r && r.width > 0 && r.height > 0);
        if (hasRect) p.rect = r;
        return {
          canvas: p.canvas,
          rect: hasRect ? r : null,
          contentRect: hasRect ? r : null,
          objectFit: S.scale === 'fit' ? 'contain' : 'fill',
        };
      };
      if (Number.isFinite(x) && Number.isFinite(y)) {
        const zenMid = isZen() ? S.zenMid : null;
        for (const p of panes.values()) {
          if (zenMid != null && p.mid !== zenMid) continue;
          if (!p.gotFrame || !p.el) continue;
          const pr = paneBounds(p);
          if (pr && x >= pr.left && x <= pr.right && y >= pr.top && y <= pr.bottom) {
            return toTarget(p);
          }
        }
      }
      return toTarget(activePane());
    },
    getPrefs: () => S.loupePrefs,
    onPrefsChange: (next) => { persistLoupePrefs(next); syncLoupeBtn(); },
    onUnpin: () => syncLoupeBtn(),
    isBlocked: loupeBlocked,
    getTopInset: loupeTopInset,
  }) : null;
  function syncLoupeBtn() {
    const b = $('#b-loupe');
    if (!b) return;
    const pinned = !!(loupeCtrl && loupeCtrl.isPinned());
    const blocked = !sessionReady() || !S.gotFrame;
    b.setAttribute('aria-pressed', String(pinned));
    b.setAttribute('aria-label', t('4K 확대 렌즈'));
    setDisabled(b, blocked, t('4K 확대 렌즈'), pinned ? t('4K 확대 렌즈 켜짐') : t('4K 확대 렌즈 · Alt 홀드 / Alt+휠 배율'));
  }
  $('#b-loupe')?.addEventListener('click', guardDisabled($('#b-loupe'), () => {
    if (!loupeCtrl) return;
    const next = !loupeCtrl.isPinned();
    if (next && S.pop) setPop(null);
    loupeCtrl.setPinned(next);
    syncLoupeBtn();
    TD.toast(loupeCtrl.isPinned() ? t('4K 확대 렌즈 켜짐') : t('4K 확대 렌즈 꺼짐'), 'info', { key: 'loupe' });
  }));

  /* ---------- v1.1 호스트의 화면 공유 일시 중지 (Feature 3) ----------
   * 켜지면 남은 픽셀을 지우고 입력 · 팝오버 · 미확정 해상도 변경을 모두 내려놓습니다. 연결은 그대로 둡니다. */
  function setPrivacy(paused, notice) {
    if (notice) {
      // Native hosts use layout epochs. The mock counts privacy changes separately.
      const epoch = notice.epoch;
      if (Number.isFinite(epoch) && (epoch < S.privacyEpoch || (ipc.isTauri && epoch < S.epoch))) return;
      S.privacyEpoch = Number.isFinite(epoch) ? epoch : S.privacyEpoch ?? 0;
      // Even a same-value resume can overtake a paused window snapshot.
      invalidateWindowRead();
    }
    const on = paused === true;
    if (S.info) S.info.privacyPaused = on;
    if (on || notice) fileManager.blockPicker(t(PAUSED_HINT));
    if (on === S.privacyPaused) return;
    S.privacyPaused = on;
    if (on) quick.closePalette();
    stats.privacyPaused = on;
    S.frameGen += 1;
    S.gotFrame = false;
    S.activeCodec = null;
    clearAllHostCursors();
    for (const p of panes.values()) clearPane(p);
    if (on) {
      releaseAll();
      resetPaneActions();
      hidePingRing();
      loupeCtrl?.hide();
      if (S.pop === 'res' || S.pop === 'clip' || S.pop === 'vdd') setPop(null);
      hideConfirm();
      // 호스트는 가리기를 먼저 풀고 멈춥니다. 그 통보를 놓쳤어도 켜진 채로 두지 않음
      if (S.curtain.active) adoptCurtain({ active: false, reason: 'privacyPaused' }, 'event');
    } else if (!S.ended && !S.reconnecting) {
      requestKey(true);
      TD.toast(t('상대가 화면 공유를 다시 시작했습니다'), 'ok', { key: 'privacy' });
    }
    fileManager.refresh();
    applyDisplay();
    renderToolbar(); renderChip(); renderVddBtns();
    if (!on) for (const p of panes.values()) pullFrame(p);
    // Native snapshots taken while paused also report controllable=false.
    if (!on && notice && ipc.isTauri && !S.controllable && !refreshing) refreshWindowSet();
  }

  /* ---------- v1.1 호스트 화면 가리기 (Feature 2) ---------- */
  // 켤 수 없는 이유 / 켜져 있던 가리기가 풀린 이유 (호스트가 보낸 reason)
  const CURTAIN_BLOCK = {
    disabledByHost: '상대 PC에서 모니터 가리기를 허용하지 않았습니다 · 상대 PC의 설정 › 원격 수신 보안 › 연결 중 권한에서 켤 수 있습니다',
    unsupportedOs: '상대 PC의 Windows 버전에서는 모니터 가리기를 지원하지 않습니다',
    viewOnly: '보기 전용에서는 상대 모니터를 가릴 수 없습니다',
    secureDesktop: '보안 화면에서는 상대 모니터를 가릴 수 없습니다',
    privacyPaused: PAUSED_HINT,
    applyFailed: '원격 PC가 모니터를 가리지 못했습니다',
  };
  const CURTAIN_LIFT = {
    localEscape: '상대 PC 앞에서 모니터 가리기를 해제했습니다 (Ctrl+Alt+Shift+Esc)',
    secureDesktop: '보안 화면이 열려 상대 모니터 가리기가 해제되었습니다',
    privacyPaused: '상대가 화면 공유를 일시 중지해 모니터 가리기가 해제되었습니다',
    unsupportedOs: '상대 PC의 Windows 버전에서는 모니터 가리기를 지원하지 않아 해제되었습니다',
    disabledByHost: '상대 PC에서 모니터 가리기 허용을 꺼서 해제되었습니다',
    viewOnly: '보기 전용으로 바뀌어 상대 모니터 가리기가 해제되었습니다',
    applyFailed: '원격 PC가 모니터 가리기를 유지하지 못해 해제되었습니다',
  };
  const secureNow = () => S.display !== 'ready' || S.info?.activeDesktop !== 'default';
  function curtainBlock() {
    const i = S.info;
    if (!sessionUp()) return sessionBlock();
    if (!hasCap('hostCurtain')) return t('상대 PC가 모니터 가리기를 지원하지 않습니다. TailnetDesk를 업데이트한 뒤 다시 연결하세요');
    if (!S.curtain.allowed) return t(S.curtain.reason === 'unsupportedOs' ? CURTAIN_BLOCK.unsupportedOs : CURTAIN_BLOCK.disabledByHost);
    if (i.viewOnly) return t(CURTAIN_BLOCK.viewOnly);
    if (secureNow()) return t(CURTAIN_BLOCK.secureDesktop);
    return '';
  }
  let curtainNote = 0;
  const announceLift = (reason) => TD.toast(t(Object.hasOwn(CURTAIN_LIFT, reason) ? CURTAIN_LIFT[reason] : '상대 모니터 가리기가 해제되었습니다'), 'warn', { key: 'curtain-lift', ms: 7000 });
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
  function syncShield(info, broadcast = false) {
    if (!info) return;
    const c = {};
    if (typeof info.hostCurtainActive === 'boolean') c.active = info.hostCurtainActive;
    if (typeof info.canHostCurtain === 'boolean') { c.allowed = info.canHostCurtain; c.reason = typeof info.hostCurtainReason === 'string' ? info.hostCurtainReason : null; }
    if ('active' in c || 'allowed' in c) adoptCurtain(c, 'info');
    // Broadcasts have no privacy ordering. Only a fresh guarded read or a
    // dedicated notice can supersede a notice on this connection.
    if (broadcast && S.privacyEpoch !== null) S.info.privacyPaused = S.privacyPaused;
    else if (typeof info.privacyPaused === 'boolean') setPrivacy(info.privacyPaused);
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
      TD.toast(t(want ? '상대 모니터를 가리지 못했습니다' : '상대 모니터 가리기를 해제하지 못했습니다') + ' · ' + shieldErr(err), 'err', { key: 'curtain' });
      renderShield();
      return;
    }
    adoptCurtain({ active: r.active === true, allowed: r.allowed === true, reason: typeof r.reason === 'string' ? r.reason : null }, 'command');
    if (want && S.curtain.active) TD.toast(t('상대 모니터를 가렸습니다 · 상대 PC에서 Ctrl+Alt+Shift+Esc로 언제든 해제할 수 있습니다'), 'ok', { key: 'curtain' });
    else if (want) TD.toast(t('상대 모니터를 가리지 못했습니다') + ' · ' + t(Object.hasOwn(CURTAIN_BLOCK, r.reason) ? CURTAIN_BLOCK[r.reason] : CURTAIN_BLOCK.applyFailed), 'warn', { key: 'curtain' });
    else if (!S.curtain.active) TD.toast(t('상대 모니터 가리기를 해제했습니다'), 'info', { key: 'curtain' });
  }
  $('#b-curtain').addEventListener('click', guardDisabled($('#b-curtain'), toggleCurtain));
  /* 재연결 유예에 들어가면 호스트가 가리기를 풀고 미확정 해상도 변경을 되돌립니다 → 이 창도 바로 같은 상태로 */
  function dropShieldsForReconnect() {
    S.privacyEpoch = null;
    clearTimeout(curtainNote); curtainNote = 0;
    if (S.curtain.active) {
      S.curtain.active = false;
      if (S.info) S.info.hostCurtainActive = false;
      TD.toast(t('연결이 끊겨 상대 모니터 가리기가 해제되었습니다'), 'warn', { key: 'curtain-lift', ms: 7000 });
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
    if (!sessionUp()) return sessionBlock();
    if (!hasCap('displayMode')) return t('상대 PC가 해상도 변경을 지원하지 않습니다. TailnetDesk를 업데이트한 뒤 다시 연결하세요');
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
        attrs: { 'data-tip': t('선택한 패널(전체화면이면 내 모니터) 크기에 가장 가까운 해상도로 바꿉니다') + '\n' + target.width + ' × ' + target.height },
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
      } else if (r.ok && r.pendingConfirm) {
        // 응답이 오기 전에 공유가 멈추거나 연결이 끊김 → 확인 띠를 띄울 수 없고 호스트가 되돌림. 뒤따르는 통보가 결과를 알림
        R.lapsed = { requestId: r.requestId, mid, mode: validMode(r.current) ? r.current : mode };
        TD.toast(t('해상도 변경을 확정하지 못했습니다 · 이전 해상도로 되돌아갈 수 있습니다'), 'warn', { key: 'res' });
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
    R.lapsed = null;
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
    // 이미 답을 보냈으면 그 결과를 기다림 (늦어도 백엔드가 10초 안에 실패로 끝냄)
    if (left > 0 || p.expired || p.acting) return;
    if (p.stuck) { rollbackFailed(); return; }
    p.expired = true;
    renderConfirm();
    // 호스트의 confirmTimeout 통보가 오지 않아도 띠를 남겨 두지 않음
    R.grace = setTimeout(() => {
      if (R.pending !== p) return;
      R.lapsed = p;
      hideConfirm();
      TD.toast(t('이전 해상도로 되돌렸는지 확인하지 못했습니다 · 원격 해상도 메뉴에서 현재 해상도를 확인하세요'), 'warn', { key: 'res' });
      refreshInfo(false);
    }, 4000);
  }
  /* 시간이 지나 호스트가 스스로 되돌리려다 실패함 — 바뀐 해상도가 그대로 남아 있음 */
  const isStuck = (r) => !r.ok && !r.reverted && r.code === 'applyFailed';
  function rollbackFailed() {
    hideConfirm();
    TD.toast(t('이전 해상도로 되돌리지 못했습니다 · 원격 해상도 메뉴에서 [원본 해상도 복원]을 누르세요'), 'err', { key: 'res' });
    refreshInfo(false);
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
  /* 호스트가 스스로 되돌린 이유 */
  const revertedText = (code) => (code === 'privacyPaused' ? t('상대가 화면 공유를 일시 중지해 해상도 변경을 되돌렸습니다')
    : code === 'confirmTimeout' || !code ? t(MODE_CODES.confirmTimeout)
      : t('이전 해상도로 되돌렸습니다') + ' · ' + modeCodeText(code));
  /* tailnet://display-mode-changed — 내 요청의 응답과 같은 내용이면 건너뛰고, 호스트가 스스로 되돌린 경우(시간 초과 등)만 알림 */
  function onModeEvent(ev) {
    if (!ev || ev.sessionId !== sessionId || S.ended) return;
    if (ev.monitorId != null && !inWin(ev.monitorId)) return;
    if (R.busy) { R.queue.push(ev); return; }
    const p = R.pending;
    // 시간이 지난 뒤의 실패 통보는 앞서 [되돌리기]가 실패한 응답과 내용이 같아도 새 소식임
    const late = isStuck(ev) && (p ? p.expired && p.requestId === ev.requestId : R.lapsed?.requestId === ev.requestId);
    if (!late && R.seen.includes(modeSig(ev))) return;
    noteResult(ev.monitorId, ev);
    if (late) { R.lapsed = null; rollbackFailed(); renderShield(); return; }
    // 호스트의 시계가 조금 빠르면 이 창의 시간이 끝나기 직전에 옴
    if (p && p.requestId === ev.requestId && isStuck(ev)) p.stuck = true;
    // 코드가 붙은 일시 거절의 메아리는 띠를 닫지 않음 (코드 없는 실패 통보는 이전처럼 시간 초과로 처리)
    if (p && p.requestId === ev.requestId && !(ev.ok && ev.pendingConfirm) && !(ev.code && softReject(ev))) {
      hideConfirm();
      if (ev.ok && !ev.reverted) TD.toast(t('해상도를 유지합니다') + ' · ' + modeText(validMode(ev.current) ? ev.current : p.mode), 'ok', { key: 'res' });
      else if (ev.ok) TD.toast(t('이전 해상도로 되돌렸습니다') + (validMode(ev.current) ? ' · ' + modeText(ev.current) : ''), 'info', { key: 'res' });
      else TD.toast(revertedText(ev.code), 'warn', { key: 'res' });
    } else if (!p && R.lapsed?.requestId === ev.requestId && ev.ok && !ev.reverted && !ev.pendingConfirm) {
      // 되돌린 것으로 알린 뒤에 '유지' 성공이 도착함 → 바로잡음
      TD.toast(t('해상도를 유지합니다') + ' · ' + modeText(validMode(ev.current) ? ev.current : R.lapsed.mode), 'ok', { key: 'res' });
      R.lapsed = null;
    } else if (!p && R.lapsed?.requestId === ev.requestId && ev.reverted) {
      TD.toast(revertedText(ev.code), 'warn', { key: 'res' });
      R.lapsed = null;
    }
    renderShield();
  }
  function flushModeEvents() {
    for (const ev of R.queue.splice(0)) onModeEvent(ev);
  }
  /* 툴바 두 버튼의 이름(언어가 바뀌면 다시) · 상태(비활성 이유 · 눌림) */
  function labelShield() {
    $('#b-res').setAttribute('aria-label', t('원격 해상도'));
    $('#b-curtain').setAttribute('aria-label', t('상대 모니터 가리기'));
    $('#res-pop').setAttribute('aria-label', t('원격 해상도'));
    confirmEl.setAttribute('aria-label', t('해상도 변경 확인'));
    if (!S.info) { $('#b-res').dataset.tip = t('원격 해상도'); $('#b-curtain').dataset.tip = t('상대 모니터 가리기'); }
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
    setDisabled(cur, !!cb, t('상대 모니터 가리기') + ' · ' + cb,
      S.curtain.active ? t('상대 모니터 가리는 중 · 눌러서 해제') : t('상대 모니터 가리기') + ' · ' + t('원격 PC의 실제 모니터를 검게 가립니다'));
    if (S.curtain.busy) cur.setAttribute('aria-busy', 'true'); else cur.removeAttribute('aria-busy');
    if (S.pop === 'res') renderRes();
    renderConfirm();
  }
  labelShield();

  /* ---------- 프레임 수신 & 디코딩 (패널별) ---------- */
  function sizeCanvas(p, w, hgt) {
    if (typeof TD.frame?.validDims === 'function' && !TD.frame.validDims(w, hgt)) return false;
    if (p.canvas.width !== w || p.canvas.height !== hgt) {
      p.canvas.width = w;
      p.canvas.height = hgt;
      syncActualSize(p);
      p.rect = null;
      p.paneRect = null;
      scheduleDragRegions();
    }
    return true;
  }
  // Hiding retires local frame work, not desktop-scoped commands or settings.
  let viewGen = 0;
  const currentFrame = (p, gen = S.frameGen, view = viewGen) => view === viewGen && gen === S.frameGen &&
    !document.hidden && !tornDown && sessionReady() && panes.get(p.mid) === p;
  async function render(p, buf, gen, view) {
    let f;
    try { f = TD.frame.parseFrame(buf); }
    catch (e) { if (!p.video) p.needsBaseline = true; throw e; }
    if (f.monitorId !== p.mid) return; // 다른 모니터 프레임은 절대 이 패널에 그리지 않음
    if (p.needsBaseline && !f.isKeyframe) { requestKey(false, p.mid); return; }
    const isVideo = typeof TD.frame.isVideoCodec === 'function'
      ? TD.frame.isVideoCodec(f.codec)
      : (f.codec === TD.frame.CODEC.H264 || f.codec === TD.frame.CODEC.HEVC);
    if (isVideo) {
      p.videoGen = gen;
      p.needsBaseline = false; // The sink drops deltas itself until it gets a keyframe.
      if (!p.video) {
        const active = () => p.video === video && currentFrame(p, p.videoGen, view);
        const video = new TD.frame.VideoCodecSink((frame) => {
          if (!active()) return;
          const dw = frame?.displayWidth, dh = frame?.displayHeight;
          const ew = video.expectedWidth, eh = video.expectedHeight;
          const isHevc = video.codec === TD.frame.CODEC.HEVC;
          if (typeof TD.frame.validDims === 'function' && !TD.frame.validDims(dw, dh)) return;
          if (ew && eh && typeof TD.frame.matchesExpectedDims === 'function'
            && !TD.frame.matchesExpectedDims(dw, dh, ew, eh)) return;
          if (frame != null && ('codedWidth' in frame || 'codedHeight' in frame) && ew && eh
            && typeof TD.frame.matchesCodedDims === 'function'
            && !TD.frame.matchesCodedDims(frame.codedWidth, frame.codedHeight, dw, dh, ew, eh, isHevc)) return;
          p.activeCodec = video.codec === TD.frame.CODEC.HEVC ? 'HEVC' : 'H.264';
          if (Number.isSafeInteger(p.pendingVideoSeq) && p.pendingVideoSeq >= 0) p.lastGoodSeq = p.pendingVideoSeq;
          if (!sizeCanvas(p, dw, dh)) return;
          p.ctx.drawImage(frame, 0, 0, p.canvas.width, p.canvas.height);
          markFrame(p);
        }, () => {
          if (active()) requestKey(true, p.mid);
        }, {
          health: p.videoHealth,
          requireDisplayDims: true,
          onCodecFallback: (detail) => { if (active()) handleHevcFallback(p, detail); },
        });
        p.video = video;
        if (S.hevcFallbackLocked && typeof video.lockHevcFallback === 'function') video.lockHevcFallback();
      }
      const waiting = p.video.waitKey;
      if (f.codec === TD.frame.CODEC.HEVC && S.hevcFallbackLocked) return;
      const errors = p.video.hevcDecodeErrors;
      const vseq = seqNum(f.sequence);
      if (vseq != null) p.pendingVideoSeq = vseq;
      // Losing a reference after successful decoding starts a new recovery.
      // Synchronous HEVC failures already requested the next IDR in onError.
      if (!p.video.feed(f)) {
        if (p.video.held(f.codec)) wakeWatchdogFast();
        else if (f.codec !== TD.frame.CODEC.HEVC ||
          (!S.hevcFallbackLocked && errors === p.video.hevcDecodeErrors)) requestKey(!waiting, p.mid);
      }
      return;
    }
    retireVideo(p, true);
    // After a lost or broken tile frame the canvas is stale, so deltas wait for a full keyframe.
    if (!p.gotFrame && !f.isKeyframe) { requestKey(false, p.mid); return; }
    try {
      const rects = await TD.frame.decodeRects(f, { inPlace: true });
      if (!currentFrame(p, gen, view)) return;
      if (f.isKeyframe) sizeCanvas(p, f.width, f.height);
      else if (p.canvas.width !== f.width || p.canvas.height !== f.height) { requestKey(false, p.mid); return; }
      p.activeCodec = null; // Until here the canvas still shows the picture of the video.
      for (const r of rects) p.ctx.putImageData(new ImageData(r.rgba, r.width, r.height), r.x, r.y);
    } catch (e) {
      if (currentFrame(p, gen, view)) p.needsBaseline = true;
      throw e;
    }
    if (f.isKeyframe) p.needsBaseline = false;
    const seq = seqNum(f.sequence);
    if (seq != null) p.lastGoodSeq = seq;
    markFrame(p);
  }
  function markFrame(p) {
    const firstFrame = !p.gotFrame;
    if (firstFrame) { p.gotFrame = true; p.el.classList.remove('waiting'); }
    if (p.drawnGen !== S.frameGen) {
      // Reused monitor IDs need fresh geometry even when the canvas size is unchanged.
      p.drawnGen = S.frameGen;
      p.rect = p.paneRect = null;
      scheduleDragRegions();
    }
    if (!S.gotFrame) { S.gotFrame = true; stage.classList.remove('waiting'); if (!S.reconnecting && !S.ended && S.display === 'ready' && !S.privacyPaused) { card(null); introduceToolbar(); } }
    let codecChanged = false;
    if (p.mid === S.activeMid || (!S.activeCodec && p.activeCodec)) {
      if (S.activeCodec !== p.activeCodec) { S.activeCodec = p.activeCodec; codecChanged = true; }
    }
    if (hevcAsked && S.activeCodec === 'HEVC') { hevcAsked = false; codecToast('HEVC'); }
    if (firstFrame || codecChanged) { if (firstFrame) { renderMoveButton(); syncLoupeBtn(); syncPingBtn(); } renderChip(); if (codecChanged) { syncChipTip(); if (S.pop === 'q') renderPop(); } }
    if (firstFrame || p.shownCodec !== paneCodec(p)) { p.shownCodec = paneCodec(p); renderPaneCodecs(); }
    const now = performance.now();
    p.lastFrameAt = now;
    S.ft[S.fti] = now; S.fti = (S.fti + 1) % FT_N;
    S.lastFrameAt = now;
    stats.framesDrawn += 1;
    loupeCtrl?.notifyFrame?.(p.canvas);
  }
  function requestKey(force, mid = null) {
    if (document.hidden || tornDown || !sessionReady()) return;
    // A decoder in error backoff drops every frame, keyframes included.
    if (!force && panes.get(mid)?.video?.held()) return;
    const key = mid != null ? mid : 'all';
    const now = performance.now();
    const last = S.keyAsked.has(key) ? S.keyAsked.get(key) : -Infinity;
    const retryMs = panes.get(mid)?.video?.waitKey ? 200 : 1000;
    if (force || now - last >= retryMs) {
      S.keyAsked.set(key, now);
      ipc.sendSessionControl(sessionId, { kind: 'requestKeyframe' }).catch(() => {});
    }
  }

  const toArrayBuffer = (buf) => {
    if (buf instanceof ArrayBuffer) return buf;
    if (!buf || !(buf.buffer instanceof ArrayBuffer)) return null;
    if (buf.byteOffset === 0 && buf.byteLength === buf.buffer.byteLength) return buf.buffer;
    return buf.buffer.slice(buf.byteOffset, buf.byteOffset + buf.byteLength);
  };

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

  const canRetryPull = (p, view) => currentFrame(p, S.frameGen, view) && !S.ipcFallback &&
    !S.leaving && !detaching && targetIds().includes(p.mid);
  // A single notification can cover a full native FIFO.
  async function pullFrame(p) {
    if (!p || S.ipcFallback || !currentFrame(p)) return;
    if (p.pulling) { p.pendingPull = 1; return; }
    if (performance.now() < p.retryAt) return; // The watchdog retries after the backoff.
    p.pulling = true;
    const view = viewGen;
    let gen = S.frameGen;
    try {
      // Collapse synchronous signals before polling. A signal during IPC may
      // arrive after the native queue was sampled, even if this read is empty.
      await Promise.resolve();
      gen = S.frameGen;
      if (!currentFrame(p, gen, view)) return;
      p.pendingPull = 0;
      for (let reads = 0; reads < TD.frame.MAX_DECODE_QUEUE; ++reads) {
        const signaled = p.pendingPull;
        p.pendingPull = 0;
        const reply = await pollFrame(p.mid);
        if (!currentFrame(p, gen, view)) {
          // An old poll can consume the first picture of a new desktop. Check
          // the FIFO once before asking for another keyframe: one may be ready.
          if (gen !== S.frameGen && p.drawnGen !== S.frameGen && reply?.byteLength &&
              (reply instanceof ArrayBuffer || ArrayBuffer.isView(reply)) && canRetryPull(p, view)) {
            p.needsBaseline = true;
            p.probeGen = S.frameGen;
            p.pendingPull = 1;
          }
          return;
        }
        if (Array.isArray(reply)) { onIpcFallback(); return; }
        const ab = toArrayBuffer(reply);
        p.lastRead = performance.now();
        if (p.probeGen === gen) {
          p.probeGen = null;
          if (!canRetryPull(p, view)) return;
          // Let an empty read or the first delta request a replacement
          // without the old stream's cooldown. A queued key needs no retry.
          if (p.needsBaseline && p.drawnGen !== gen) {
            S.keyAsked.delete(p.mid);
            if (!ab?.byteLength) requestKey(false, p.mid);
          }
        }
        if (!ab?.byteLength) {
          recovered(p);
          break;
        }
        await render(p, ab, gen, view);
        if (!currentFrame(p, gen, view)) return;
        // Keep signals from earlier reads until an empty poll confirms the tail.
        p.pendingPull ||= signaled;
        recovered(p);
      }
    } catch (e) {
      if (!canRetryPull(p, view)) return;
      const now = performance.now();
      // Failures from before a desktop or connection change do not count.
      if (gen !== S.frameGen) {
        // A lost reply may still have taken a frame of the new stream.
        if (e === pollLost && p.drawnGen !== S.frameGen) { p.needsBaseline = true; requestKey(true, p.mid); }
        p.pendingPull = 1; // This request held back the pulls of the new stream.
        return;
      }
      if (e === pollLost) {
        // The lost reply may have carried a frame that later deltas depend on.
        p.needsBaseline = true;
        retireVideo(p, true);
      }
      p.failures += 1;
      p.failSince ||= now;
      p.retryAt = now + Math.min(RETRY_MAX_MS, RETRY_MIN_MS * 2 ** Math.min(p.failures - 1, 5));
      if (p.failures % 10 === 1) console.warn('frame', TD.i18n.code(ipc.rawErr(e)) || 'error');
      requestKey(p.failures === 1 || e === pollLost, p.mid);
      wakeWatchdogFast();
      if (now - p.failSince >= FAIL_LIMIT_MS && !S.reconnecting) failFrames(() => ipc.errText(e));
    } finally {
      // A restored pane may already be polling while an old IPC promise settles.
      if (view === viewGen) {
        p.pulling = false;
        if (p.pendingPull) setTimeout(() => { if (view === viewGen && p.pendingPull && !p.pulling) pullFrame(p); }, 0);
      }
    }
  }
  function scheduleWatchdog(ms) {
    if (document.hidden || tornDown || S.ended) return;
    clearTimeout(watchdogTimer);
    watchdogDelay = ms;
    watchdogTimer = setTimeout(frameWatchdog, ms);
  }
  function wakeWatchdogFast() {
    if (!S.ended && watchdogTimer && watchdogDelay > WATCHDOG_FAST_MS) scheduleWatchdog(WATCHDOG_FAST_MS);
  }
  function frameWatchdog() {
    watchdogTimer = 0;
    if (document.hidden || tornDown || S.ended) return;
    const now = performance.now();
    let needFast = false;
    for (const p of panes.values()) {
      if (!canApplyHostCursor()) {
        if (p.hostCursorBaked || p.hostCursorShape !== 'default' || p.canvas.dataset.cursor) clearHostCursor(p);
      } else if (p.hostCursorBaked) {
        const latest = Math.max(p.lastFrameAt || 0, p.hostCursorBakedAt || 0);
        if (now - latest >= HOST_CURSOR_STALL_MS) {
          clearHostCursorBaked(p);
          syncHostCursor(p);
        } else {
          needFast = true;
        }
      }
      if (!currentFrame(p)) continue;
      const recovering = !p.gotFrame || !!p.video?.waitKey || p.needsBaseline || p.failures > 0;
      if (recovering || p.pulling) needFast = true;
      const threshold = recovering ? BACKUP_PULL_FAST_MS : BACKUP_PULL_IDLE_MS;
      if (p.pulling || now - p.lastRead < threshold) continue;
      // A dropped final delta may leave no further events to retry recovery.
      if (p.video?.waitKey || p.needsBaseline) requestKey(false, p.mid);
      stats.backupPulls++;
      pullFrame(p);
    }
    scheduleWatchdog(needFast ? WATCHDOG_FAST_MS : WATCHDOG_IDLE_MS);
  }
  chipTimer = setInterval(renderChip, 500);

  /* ---------- 입력 (패널별 좌표 → 그 패널의 monitorId) ---------- */
  // Preserve FIFO across resets. Only explicit key cleanup can cross a generation boundary.
  let inputTail = Promise.resolve(), pendingMotion = null, abortPasteWait = null;
  // A copy on the remote PC takes a moment to reach this one. A paste chord right after it means
  // that copy, so the older local clipboard must not be uploaded over it.
  const REMOTE_COPY_MS = 2000;
  let remoteCopyAt = -Infinity;
  function queueInput(invoke, cleanup = false) {
    pendingMotion = null; // Never combine motion across a key, button, command or release.
    const gen = S.inputGen;
    const pending = inputTail.then(() => (cleanup || gen === S.inputGen) ? invoke() : false);
    inputTail = pending.catch(() => {}); // Report failures to the caller without blocking later input.
    return pending;
  }
  // The paste key waits for the clipboard. Without it the remote PC would paste what it had before, so a failed
  // chord is not sent. The answer `false` is no failure: it also means that there is nothing to send.
  function queuePasteSync() {
    const chord = { failed: false };
    queueInput(() => new Promise((resolve) => {
      let settled = false;
      const done = (failed) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        if (abortPasteWait === stop) abortPasteWait = null;
        chord.failed = failed;
        if (failed) TD.toast(t('클립보드를 원격 PC에 전달하지 못해 붙여넣지 않았습니다 · 잠시 후 다시 붙여넣으세요'), 'err', { key: 'paste-sync' });
        resolve(false);
      };
      const stop = () => done(false), fail = () => done(true);
      abortPasteWait = stop;
      // Outlasts the backend's 2.5 s flush wait, so a large screenshot is not overtaken.
      const timer = setTimeout(fail, 3000);
      Promise.resolve(ipc.clipboardSyncForPaste(sessionId)).then(stop, fail);
    }));
    return chord;
  }
  function send(event, chord) {
    return queueInput(() => (chord?.failed ? false : ipc.sendSessionInput(sessionId, event)), event.kind === 'releaseAllKeys')
      .catch((e) => { if (!S.ended) console.warn('input', TD.i18n.code(ipc.rawErr(e)) || 'error'); });
  }
  /* focusLost: the release of a held key goes elsewhere. Otherwise what is still down stays local until it is let go. */
  function invalidateInput(focusLost = false) {
    S.inputGen += 1;
    if (abortPasteWait) abortPasteWait();
    remoteCopyAt = -Infinity; // The user may copy something else here after leaving the viewer.
    pendingMotion = null;
    clearTimeout(S.move.timer);
    S.move.timer = null;
    S.move.queued = null;
    if (S.buttons.size > 0) S.staleButtons = true;
    for (const pane of panes.values()) pane.raw = null;
    if (focusLost) { K.swallow.clear(); mods.reset(); } else mods.forget();
    K.paste.clear(); K.typed.clear();
    S.pressed.clear(); S.buttons.clear();
  }
  async function releaseAll(focusLost = false) {
    invalidateInput(focusLost);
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
  const pixelEdge = (css, dpr) => Math.round(css * dpr + 0.001);
  const pixelAt = (css, dpr) => Math.floor(css * dpr + 0.05);
  function viewportPixels(dpr) {
    // The fixed stage spans the WebView. Unlike innerWidth/Height it retains
    // the half CSS pixel that can be two HWND client pixels at 400% scale.
    if (!dragViewport) {
      const r = stage.getBoundingClientRect();
      dragViewport = [pixelEdge(r.width, dpr), pixelEdge(r.height, dpr)];
    }
    return dragViewport;
  }
  function scheduleDragRegions() {
    if (!regionsFrame && (hasSibling() || regionsPublished)) regionsFrame = requestAnimationFrame(publishDragRegions);
  }
  const dragPicture = p => p.gotFrame && p.drawnGen === S.frameGen && (!isZen() || p.mid === S.zenMid);
  // A sibling cannot ask this WebView where its canvas is on every move. Publish
  // only client-relative geometry; Windows supplies live placement and z-order.
  function publishDragRegions() {
    regionsFrame = 0;
    const regions = [], dpr = window.devicePixelRatio || 1;
    if (!tornDown && !document.hidden && hasSibling() && canInput()) {
      const edges = (l, t, r, b) => [pixelEdge(l, dpr), pixelEdge(t, dpr), pixelEdge(r, dpr), pixelEdge(b, dpr)];
      for (const p of panes.values()) {
        if (!dragPicture(p)) continue;
        const clip = paneBounds(p), r = p.rect || contentRect(p);
        if (!clip || !r.width || !r.height) continue;
        p.rect = r;
        regions.push({ monitorId: p.mid, image: edges(r.left, r.top, r.left + r.width, r.top + r.height),
          clip: edges(clip.left, clip.top, clip.right, clip.bottom) });
      }
    }
    if (!regions.length && !regionsPublished) return;
    regionsPublished = !!regions.length;
    ipc.setViewerDragRegions(sessionId, S.epoch ?? 0, viewportPixels(dpr), regions)
      .catch(e => { if (!tornDown && !S.ended) console.warn('viewer drag regions', TD.i18n.code(ipc.rawErr(e)) || 'error'); });
  }
  /* The host multiplies the ratio by (size - 1), so send the pixel index over (size - 1), not a share of the width.
   * Painting snaps the edges to physical pixels (half up), so count between the same edges. */
  function axisNorm(client, start, length, remote) {
    const dpr = window.devicePixelRatio > 0 ? window.devicePixelRatio : 1;
    const first = pixelEdge(start, dpr), count = pixelEdge(start + length, dpr) - first;
    const pointed = pixelAt(client, dpr) - first;
    // Match the half-open picture published for native hit testing, even
    // when the CSS boundary falls a fraction of a pixel into the letterbox.
    const inside = pointed >= 0 && pointed < count;
    if (!(remote > 1) || count < 2) return { at: Math.min(1, Math.max(0, (client - start) / length)), inside };
    const i = Math.min(count - 1, Math.max(0, pointed));
    // Enlarged or 1:1: the remote pixel under the pointer. Reduced: spread evenly so both edges stay reachable.
    const pixel = remote <= count ? Math.floor((i + 0.5) * remote / count) : Math.round(i * (remote - 1) / (count - 1));
    return { at: pixel / (remote - 1), inside };
  }
  function norm(e, p) {
    const r = p.rect || contentRect(p);
    if (!r.width || !r.height) return { px: e.clientX, py: e.clientY, x: 0, y: 0, inside: false, mid: p.mid };
    p.rect = r;
    const x = (e.clientX - r.left) / r.width, y = (e.clientY - r.top) / r.height;
    if (!Number.isFinite(x) || !Number.isFinite(y)) return { px: e.clientX, py: e.clientY, x: 0, y: 0, inside: false, mid: p.mid };
    // The stream may be smaller than the monitor: count in monitor pixels to keep their precision.
    const m = monById(p.mid);
    const ax = axisNorm(e.clientX, r.left, r.width, m?.width || p.canvas.width);
    const ay = axisNorm(e.clientY, r.top, r.height, m?.height || p.canvas.height);
    return { px: e.clientX, py: e.clientY, x: ax.at, y: ay.at, inside: ax.inside && ay.inside, mid: p.mid };
  }
  // Pointer capture stays on the canvas that received DOWN. Its event target
  // is not the picture under the cursor, especially with scrolled 1:1 views.
  function dragPoint(e) {
    const dpr = window.devicePixelRatio || 1;
    const px = pixelAt(e.clientX, dpr), py = pixelAt(e.clientY, dpr);
    const [width, height] = viewportPixels(dpr);
    if (px < 0 || py < 0 || px >= width || py >= height) {
      return hasSibling() ? { external: true, px, py } : null;
    }
    for (const p of panes.values()) {
      if (!dragPicture(p)) continue;
      const b = paneBounds(p);
      if (!b || px < pixelEdge(b.left, dpr) || py < pixelEdge(b.top, dpr) ||
          px >= pixelEdge(b.right, dpr) || py >= pixelEdge(b.bottom, dpr)) continue;
      const n = norm(e, p);
      return n.inside ? n : null;
    }
    // Hold the last real position across dividers and letterboxing. Sending
    // the source's clamped edge here would trigger Windows' edge snap.
    return null;
  }
  function trackPictureDrag(press, next) {
    const previous = press.last;
    press.last = next;
    if (next === previous || (next && previous && next.mid === previous.mid)) return false;
    // A delayed source edge can trigger Snap while the pointer is in a
    // divider. Discard only unsent motion, never a press or a wheel action.
    clearTimeout(S.move.timer);
    S.move.timer = S.move.queued = null;
    if (pendingMotion && !pendingMotion.follow) {
      pendingMotion.point = null;
      pendingMotion = null;
    }
    if (!next && ipc.isTauri && canInput()) {
      // A move already accepted by native may still be waiting for the writer.
      // Clear it once on gap entry, in the same FIFO as the press and release.
      const epoch = S.epoch;
      queueInput(() => press.sent && epoch === S.epoch && canInput() && ipc.sendViewerDrag(sessionId, null, null, epoch));
    }
    return true;
  }
  function finishPictureDrag(n) {
    if (!n?.inside || n.mid === S.activeMid || S.buttons.size || !canInput()) return;
    setActive(n.mid);
    focusCanvas();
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
    const current = () => generation === S.inputGen && canInput() &&
      (point.external ? hasSibling() : pane?.gotFrame && panes.get(point.mid) === pane);
    const request = queueInput(async () => {
      if (entry === pendingMotion) pendingMotion = null;
      const n = entry.point;
      if (!n || !current()) return;
      if (n.external) {
        if (await ipc.sendViewerDrag(sessionId, n.px, n.py)) stats.movesSent++;
        return;
      }
      stats.movesSent++;
      stats.lastMove = { monitorId: n.mid, normX: n.x, normY: n.y };
      const move = { kind: 'mouseMove', ...stats.lastMove };
      // Direct and chorded presses share this path after the current input check.
      if (press && follow.button === 'left' && S.suppressEdgeSnap && S.info.activeDesktop === 'default' && hasCap('suppressEdgeSnap')) {
        follow.suppressEdgeSnap = true;
      }
      // Native dispatch validates the coordinate and action under the same ownership check.
      if (ipc.isTauri && follow) {
        const sent = await ipc.sendSessionInput(sessionId, move, follow);
        if (press) {
          press.sent = !!sent;
          if (!sent) for (const [k, v] of S.buttons) if (v === press) S.buttons.delete(k);
        }
        if (sent === false) { stats.movesRejected++; S.move.last = 0; pane.raw = null; }
        return;
      }
      const moved = await ipc.sendSessionInput(sessionId, move);
      if (moved === false) {
        stats.movesRejected++;
        S.move.last = 0;
        pane.raw = null;
        if (press) for (const [k, v] of S.buttons) if (v === press) S.buttons.delete(k);
        return;
      }
      if (!moved || !follow || !current()) return;
      const sent = await ipc.sendSessionInput(sessionId, follow);
      if (press) {
        press.sent = !!sent;
        if (!sent) for (const [k, v] of S.buttons) if (v === press) S.buttons.delete(k);
      }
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
    const multiplePictures = () => (isSplit() && !isZen()) || hasSibling();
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
        if (n && (n.external || panes.get(n.mid)?.gotFrame)) sendMove(n);
        else if (n && S.move.queued) sendMove(S.move.queued);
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
        if (!(e.buttons & mask) || S.buttons.has(b) || !n || n.external || !panes.get(n.mid)?.gotFrame) continue;
        changed = true;
        moved = true;
        clearTimeout(S.move.timer); S.move.timer = null;
        const press = { pointerId: e.pointerId, sent: false, last: n };
        S.buttons.set(b, press);
        sendMove(n, { kind: 'mouseButton', button: b, pressed: true }, press);
      }
      if (changed && !S.buttons.size) {
        if (cv.hasPointerCapture(e.pointerId)) cv.releasePointerCapture(e.pointerId);
        finishPictureDrag(n);
      }
      return changed;
    }
    const onMove = (e) => {
      if (!canInput() || paneDrag || fileManager.dropping() || !acceptsDrops()) return false;
      if (!e.buttons) S.staleButtons = false;
      if (e.buttons && !S.buttons.size && !S.staleButtons) return false;
      const left = S.buttons.get('left');
      if (left && left.pointerId !== e.pointerId) return false;
      const n = left && multiplePictures() ? dragPoint(e) : norm(e, p);
      if (n?.inside) picker.point(n.mid, e);
      const crossing = left && trackPictureDrag(left, n);
      if (syncButtons(e, n)) return true;
      if (!n) return true; // A captured gap sample also supersedes an earlier raw move.
      if ((!n.inside || !p.gotFrame) && !S.buttons.size) return false;
      // Only native hit testing distinguishes a sibling from a gap. Replace an
      // unsent lookup now, before the FIFO can dispatch it ahead of the timer.
      const replaceLookup = n.external && pendingMotion?.point.external;
      const since = performance.now() - S.move.last;
      if (crossing || replaceLookup || since >= MOVE_INTERVAL_MS) {
        clearTimeout(S.move.timer); S.move.timer = null;
        sendMove(n);
        return true;
      }
      S.move.queued = n;
      if (!S.move.timer) S.move.timer = setTimeout(() => { S.move.timer = null; if (S.move.queued && canInput()) sendMove(S.move.queued); }, Math.ceil(MOVE_INTERVAL_MS - since));
      return true;
    };
    // Raw updates skip frame alignment. The aligned pointermove that follows repeats the last raw
    // sample, so drop only that echo: chorded buttons arrive as pointermove alone.
    if ('onpointerrawupdate' in window) cv.addEventListener('pointerrawupdate', (e) => {
      if (onMove(e)) p.raw = { id: e.pointerId, buttons: e.buttons, at: e.timeStamp, gen: S.inputGen };
    });
    cv.addEventListener('pointermove', (e) => {
      const r = p.raw;
      if (r && e.isTrusted && r.gen === S.inputGen && r.id === e.pointerId && r.buttons === e.buttons && e.timeStamp <= r.at) return;
      onMove(e);
    });
    cv.addEventListener('pointerleave', () => { p.raw = null; });
    cv.addEventListener('pointerdown', (e) => {
      p.raw = null;
      S.staleButtons = false;
      if (S.buttons.size || paneDrag || fileManager.dropping() || !acceptsDrops()) return;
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
      const isViewOnly = !!(S.info && S.info.viewOnly);
      if (e.button === 0 && canPointerPing() && (isViewOnly || S.pingMode || (e.ctrlKey && e.shiftKey && !e.altKey))) {
        e.preventDefault();
        const nx = Math.max(0, Math.min(10000, Math.round(n.x * 10000)));
        const ny = Math.max(0, Math.min(10000, Math.round(n.y * 10000)));
        showPingRing(e.clientX, e.clientY);
        ipc.sendPointerPing(sessionId, p.mid, nx, ny).catch((err) => {
          TD.toast(ipc.errText(err), 'warn', { key: 'pointer-ping' });
        });
        return;
      }
      if (!canInput()) { if (S.info && S.info.viewOnly) TD.toast(t('보기 전용 모드입니다'), 'warn', { key: 'view-only' }); return; }
      mods.flush(e);
      const b = BTN[e.button]; if (!b) return;
      e.preventDefault();
      cv.setPointerCapture(e.pointerId);
      clearTimeout(S.move.timer); S.move.timer = null;
      const press = { pointerId: e.pointerId, sent: false, last: n };
      S.buttons.set(b, press);
      sendMove(n, { kind: 'mouseButton', button: b, pressed: true }, press);
    });
    cv.addEventListener('pointerup', (e) => {
      p.raw = null;
      if (!e.buttons) S.staleButtons = false;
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
      // UP can be the first sample in the destination. Queue it before the
      // release, even if a throttled position still names the previous screen.
      const left = S.buttons.get('left');
      const dragging = left?.pointerId === e.pointerId && multiplePictures();
      const end = dragging && canInput() ? dragPoint(e) : null;
      const last = left?.last;
      if (dragging) trackPictureDrag(left, end);
      // A sibling may have moved or repainted while the pointer stood still.
      const final = end && (end.external || end.mid !== last?.mid || end.x !== last?.x || end.y !== last?.y) ? end : S.move.queued;
      if (final) { clearTimeout(S.move.timer); S.move.timer = null; sendMove(final); }
      for (const [name, press] of toRelease) {
        S.buttons.delete(name);
        queueInput(() => press.sent && ipc.sendSessionInput(sessionId, { kind: 'mouseButton', button: name, pressed: false }))
          .catch(() => releaseAll());
      }
      finishPictureDrag(end);
    });
    for (const name of ['pointercancel', 'lostpointercapture']) cv.addEventListener(name, e => {
      p.raw = null;
      if ([...S.buttons.values()].some(press => press.pointerId === e.pointerId)) releaseAll();
    });
    cv.addEventListener('contextmenu', (e) => e.preventDefault());
    cv.addEventListener('wheel', (e) => {
      if (e.altKey && loupeCtrl && loupeCtrl.isActive()) return;
      if (!canInput() || paneDrag || S.pop || !acceptsDrops() || !p.gotFrame) return;
      e.preventDefault();
      const n = norm(e, p);
      if (!n.inside) return;
      const unit = e.deltaMode === 1 ? 40 : e.deltaMode === 2 ? 800 : 1;
      const clamp = (v) => Math.max(-32768, Math.min(32767, Math.round(v)));
      const dy = clamp(-e.deltaY * unit * 1.2), dx = clamp(e.deltaX * unit * 1.2);
      if (dx || dy) {
        mods.flush(e);
        clearTimeout(S.move.timer); S.move.timer = null;
        sendMove(n, { kind: 'mouseWheel', deltaX: dx, deltaY: dy });
      }
    }, { passive: false });
  }

  // Only modifiers participating in current local bindings need deferred delivery.
  const isShift = (code) => code === 'ShiftLeft' || code === 'ShiftRight';
  // swallow: keys whose repeats a local command keeps · paste: key → its chord, until it is released. S.pressed has the normal keys the remote PC has got,
  // typed those that went there as a character, because they have no scan code.
  const K = { swallow: new Set(), paste: new Map(), typed: new Set() };
  const mods = TD.modifierKeys.create((code, pressed) => sendKey(code, pressed));
  function resolveCode(e) {
    // Korean IME keys may be reported on the physical right Alt/Ctrl switches.
    if (e.key === 'HangulMode') return 'Lang1';
    if (e.key === 'HanjaMode') return 'Lang2';
    if (TD.scancodes.fromCode(e.code)) return e.code;
    if (TD.modifierKeys.family(e.key + 'Left')) return e.key + (e.location === 2 ? 'Right' : 'Left');
    if (e.key === 'AltGraph') return 'AltRight';
    return e.code;
  }
  function sendKey(code, pressed) {
    const k = TD.scancodes.fromCode(code);
    if (k) send({ kind: 'key', scancode: k.scancode, extended: k.extended, pressed, virtualKey: k.virtualKey }, K.paste.get(code));
  }
  function localAction(e) {
    const cmd = quick.command(e);
    if (cmd === 'search') return quick.openPalette;
    if (cmd === 'dock') return quick.toggle;
    if (cmd === 'toolbar') return () => toggleToolbar(true);
    if (cmd === 'cycle') return () => cycleMonitor();
    if (cmd === 'disconnect') return disconnect;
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
    const modifier = !!TD.modifierKeys.family(code);
    if (e.repeat && (modifier ? mods.state(code) !== 'sent' : K.swallow.has(code))) { e.preventDefault(); return; }
    const ae = document.activeElement;
    const onDesktop = isCanvas(ae) || ae === document.body;
    // Navigation and activation keys still belong to the focused local control.
    if (!onDesktop && !e.ctrlKey && !e.altKey && !e.metaKey &&
        (/^(?:Tab|Enter|NumpadEnter|Space|Escape|Arrow\w+|Home|End|PageUp|PageDown)$/.test(code) ||
         ae?.matches('select, [role="combobox"]'))) return;
    const act = localAction(e);
    if (act && !(leavingNow() && !mayClose() && act !== disconnect)) {
      e.preventDefault();
      K.swallow.add(code);
      if (e.repeat) return;
      stats.localShortcuts += 1;
      act();
      return;
    }
    if (S.pop || !onDesktop) return;
    if (leavingNow()) {
      K.swallow.add(code);
      // Tab would take the focus away and F5 reach the page. Closing the window stays possible.
      if (!(e.altKey && code === 'F4') && !(mayClose() && code === 'Tab')) e.preventDefault();
      return;
    }
    if (!canInput() || !activePane()?.gotFrame) return;
    e.preventDefault();
    // The first press was not for the remote PC, or it has been told to let go.
    if (e.repeat && !modifier && !S.pressed.has(code) && !K.typed.has(code || e.key)) return;
    // 렌즈(Alt)와 분할 확대(Ctrl+Alt+Z)도 보조키를 쓴다. 쓰임이 정해질 때까지 보내지 않는다.
    const asModifier = quick.holdsModifier(code) || (!!loupeCtrl && e.key === 'Alt') ||
      (isSplit() && /^(?:Control|Alt)(?:Left|Right)$/.test(code));
    // The remote PC has the other Shift already, or a drag is on its way there: this one goes there too.
    if (asModifier && !S.pressed.size && !S.buttons.size && mods.sent().every(key => isShift(key) && !isShift(code))) {
      mods.hold(code);
      return;
    }
    const k = TD.scancodes.fromCode(code);
    if (modifier) { mods.press(code, e); return; }
    if (k || e.key?.length === 1) mods.flush(e);
    if (k) {
      // Some WebView2 / IME paths deliver Shift only as a flag on the next key.
      const temporaryShift = e.shiftKey && !mods.sent().some(isShift);
      const isPasteChord = !e.repeat && S.clipSync && !S.info?.viewOnly && (
        (code === 'KeyV' && e.ctrlKey && !e.altKey && !e.metaKey)
        || (code === 'Insert' && e.shiftKey && !e.ctrlKey && !e.altKey && !e.metaKey)
      );
      if (e.ctrlKey && !e.altKey && !e.metaKey && /^(KeyC|KeyX|Insert)$/.test(code)) remoteCopyAt = performance.now();
      if (!e.repeat) K.paste.delete(code);
      if (isPasteChord && performance.now() - remoteCopyAt > REMOTE_COPY_MS &&
          typeof ipc.clipboardSyncForPaste === 'function') K.paste.set(code, queuePasteSync());
      if (temporaryShift) sendKey('ShiftLeft', true);
      S.pressed.add(code);
      sendKey(code, true);
      if (temporaryShift) sendKey('ShiftLeft', false);
      // IME toggle keys may never generate a keyup.
      if (k.virtualKey === 0x15 || k.virtualKey === 0x19) { S.pressed.delete(code); sendKey(code, false); }
    } else if (e.key && e.key.length === 1) {
      K.typed.add(code || e.key);
      send({ kind: 'unicodeChar', ch: e.key, pressed: true });
      send({ kind: 'unicodeChar', ch: e.key, pressed: false });
    }
  });
  window.addEventListener('keyup', (e) => {
    const { was, alone, lone } = lifted;
    const code = was === 'up' ? resolveCode(e) : lifted.code;
    if (was !== 'up') e.preventDefault(); // One that was sent has been released already.
    if (was === 'held') {
      // A modifier-only shortcut fires on release, never when it prefixed a remote input.
      const onPicture = (isCanvas(document.activeElement) || document.activeElement === document.body) && !S.pop &&
        !TD.dialogOpen() && !picker.active() && !TD.monitorMenu.active();
      const act = alone && onPicture && !S.pressed.size && !S.buttons.size && localAction(e);
      if (act) {
        stats.localShortcuts++;
        act();
      } else if (lone && onPicture && !(e.key === 'Alt' && loupeCtrl?.tookAlt()) && canInput() && activePane()?.gotFrame) mods.tap(code, e);
    }
    K.typed.delete(code || e.key);
    if (K.swallow.delete(code) && !S.pressed.has(code)) { e.preventDefault(); return; }
    if (!S.pressed.delete(code)) return;
    e.preventDefault();
    sendKey(code, false);
    K.paste.delete(code);
  });
  // 키 고착 방지: 포커스 상실 · 숨김 · 창 닫힘 시 즉시 ReleaseAllKeys
  let hadBlur = false;
  window.addEventListener('blur', () => {
    hadBlur = true;
    if (copiedFiles) setPop(null);
    clearAllHostCursors();
    releaseAll(true);
    loupeCtrl?.hide();
    syncLoupeBtn();
  });
  document.addEventListener('visibilitychange', () => {
    if (tornDown) return;
    if (document.hidden) {
      viewGen++;
      clearTimeout(watchdogTimer); watchdogTimer = 0;
      S.gotFrame = false;
      S.activeCodec = null;
      S.keyAsked.clear();
      S.ft.fill(0);
      for (const p of panes.values()) {
        p.pulling = false;
        p.pendingPull = 0;
        clearPane(p);
      }
      // A hidden document can stop running animation frames immediately.
      cancelAnimationFrame(regionsFrame);
      publishDragRegions();
      if (copiedFiles) setPop(null);
      clearMetrics(); keptCursors.clear(); releaseAll(true); loupeCtrl?.hide(); syncLoupeBtn();
      return;
    }
    if (S.ended) return;
    if (S.reconnecting) refreshWindowSet();
    // One request refreshes the whole subscription. Each pane can retry independently.
    if (panes.size && sessionReady()) {
      requestKey(true);
      const asked = S.keyAsked.get('all');
      for (const p of panes.values()) {
        S.keyAsked.set(p.mid, asked);
        if (!p.gotFrame) p.needsBaseline = true;
        pullFrame(p);
      }
    }
    scheduleWatchdog(WATCHDOG_FAST_MS);
    renderChip();
  });
  const unsubs = [];
  let tornDown = false;
  // Only a listener the screen depends on may stop the start. The rest are logged and skipped.
  async function addSub(promise, required = false) {
    let off;
    try { off = await promise; }
    catch (e) {
      if (required) throw e;
      console.warn('listen', TD.i18n.code(ipc.rawErr(e)) || 'error');
      return null;
    }
    if (typeof off === 'function') {
      if (tornDown) { try { off(); } catch { /* ignore */ } }
      else unsubs.push(off);
    }
    return off;
  }
  function releaseSubs() {
    for (const off of unsubs.splice(0)) { try { off(); } catch { /* ignore */ } }
  }
  window.addEventListener('pagehide', () => {
    tornDown = true;
    cancelAnimationFrame(regionsFrame);
    if (regionsPublished) publishDragRegions();
    forgetCopiedFiles();
    stopTimers();
    releaseSubs();
    canvasBounds.disconnect();
    panesBounds?.disconnect();
    window.removeEventListener('resize', invalidateRects);
    fileManager?.destroy?.();
    toolbarTools?.destroy?.();
    loupeCtrl?.destroy();
    clearAllHostCursors();
    if (dprQuery) { dprQuery.removeEventListener('change', onDprChange); dprQuery = null; }
    releaseAll();
    for (const p of panes.values()) if (p.video) { p.video.close(); p.video = null; }
    ipc.unregisterWindow(sessionId);
  });

  /* ---------- 설정 · 언어 (전 창 동기화) ---------- */
  /* An event that came while a change was on its way can be newer than the answer. Returns the newest of the two. */
  function newestPrefs(saved) {
    if (saved && !(saved.revision < S.prefsSnapshot?.revision)) S.prefsSnapshot = Object.assign({}, saved);
    return saved && S.prefsSnapshot;
  }
  let prefsVersion = 0;
  let lastFocusPrefsAt = -Infinity;
  function adoptPrefs(p, fromEvent = false, revision = clipRevision, clickRead = clickRevision) {
    if (!p || p.revision < S.prefsSnapshot?.revision) return;
    if (fromEvent) {
      prefsVersion++;
      lastFocusPrefsAt = performance.now();
    }
    S.prefsSnapshot = Object.assign({}, p);
    adoptLoupePrefs(p);
    ipc.applyTheme(p.theme);
    if (p.language && TD.i18n.pref !== p.language) TD.i18n.setPref(p.language);
    if (!writingItems) applyHidden(toolbarItems(TD.toolbarHidden(p)));
    if (typeof p.clipboardAutoSync === 'boolean') {
      if (fromEvent) adoptClipDefault(p.clipboardAutoSync);
      else if (!S.clipBusy && revision === clipRevision) S.clipSync = p.clipboardAutoSync;
    }
    if (typeof p.autoCopySentFilePath === 'boolean' && !S.clipFilePathBusy) S.clipFilePath = p.autoCopySentFilePath;
    if (typeof p.toolbarClickOnly === 'boolean' && (fromEvent || (!S.clickOnlyBusy && clickRead === clickRevision))) {
      if (fromEvent) ++clickRevision;
      applyClickOnly(p.toolbarClickOnly);
      rememberClickOnly(p.toolbarClickOnly);
    }
    if (typeof p.monitorBarCollapsed === 'boolean' && !S.barBusy) applyBarSetting(p.monitorBarCollapsed);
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
      // With nothing read so far, an older answer is better than none. The newer one still comes.
      if (version === prefsVersion || !S.prefsSnapshot) adoptPrefs(current, false, revision, clickRead);
    } catch { /* Keep the last known settings if this read fails. */ }
  }
  function relabel() {
    chipMs.dataset.tip = t('연결 왕복 시간');
    quick.relabel();
    renderToolbar(); renderChip(); renderPanes(); setTitle(); drawCard();
    if (S.pop === 'help') shortcutEditor.open();
    if (S.pop === 'custom') renderCustom();
    fileManager.relabel();
    syncSnapBtn(); syncFullscreen(); syncLoupeBtn(); syncPingBtn(); renderVddBtns(); toolbarTools.refresh();
    labelShield(); renderShield();
  }
  TD.i18n.onChange(relabel);

  /* ---------- 시작 ---------- */
  function adopt(info) {
    S.info = info;
    syncCodecState(info);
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
      if (!info) { ended(lostSpec); return; }
      if (info.state === 'reconnecting' || info.state === 'disconnected') { onSessionState(info, true); return; }
      if (S.reconnecting && info.state === 'connected') S.epoch = null;
      if (Number.isFinite(info.epoch) && info.epoch < S.epoch) {
        if (awaitingSnapshot || recoverySelection) {
          if (++snapshotFailures < 3) refreshPending = true;
          else ended(lostSpec);
        }
        return;
      }
      // The first epoch after a reconnect is no change: a cursor that came before this answer belongs to it.
      if (S.epoch === null && Number.isFinite(info.epoch)) S.epoch = info.epoch;
      // A desktop, permission or session event can precede the last listener.
      // Apply the complete per-window snapshot before enabling input.
      snapshotFailures = 0;
      const controlLost = !S.info.viewOnly && info.viewOnly;
      S.info = Object.assign({}, S.info, info, { activeMonitorId: S.activeMid });
    syncCodecState(S.info);
      if (controlLost) releaseAll();
      if (Array.isArray(info.openMonitorIds)) S.openIds = info.openMonitorIds.slice();
      const mine = Array.isArray(info.windowMonitors) ? info.windowMonitors : [];
      const ordered = splitOrder(mine);
      const recovering = !!recoverySelection;
      if (recovering) {
        const [restored] = TD.layout.restore(mons(), recoverySelection);
        const kept = ordered.includes(restored);
        if (ordered.length) S.activeMid = kept ? restored : ordered[0];
        // Zoom is a selection too. Its old capture ID may now show a different PC screen.
        S.zenMid = kept && recoverySelection.zoomed && ordered.length > 1 ? restored : null;
        const lost = S.openIds.length < recoverySelection.openCount;
        if (lost || (!kept && recoverySelection.ids.length)) {
          preserveSavedLayout = true;
          const text = lost ? '이 모니터가 원격 PC에서 분리되었습니다' : TD.layout.noticeText('changed');
          if (!S.leaving) TD.toast(t(text), 'warn', { key: 'mon-removed' });
        }
      }
      recoverySelection = null;
      awaitingSnapshot = false;
      if (ordered.length && (recovering || ordered.length !== S.winIds.length || ordered.some((id, i) => id !== S.winIds[i]))) {
        const shrunk = S.winIds.length > 1 && ordered.length < S.winIds.length;
        layoutPanes(ordered);
        if (shrunk) preserveSavedLayout = true;
        else rememberLayout();
      } else if (!mons().length && S.winIds.length) layoutPanes([]);
      S.info.activeMonitorId = S.activeMid;
      setDisplay(info.displayState || (mons().length ? 'ready' : 'waitingDisplay'), { uipi: !!info.uipiBlocked, epoch: info.epoch, controllable: info.controllable });
      syncShield(info);
      applyMode(); renderPanes(); renderToolbar(); renderChip(); setTitle();
      if (S.reconnecting) onSessionState(info, true);
      const cursors = [...keptCursors.values()];
      keptCursors.clear();
      cursors.forEach(onHostCursorState);
    } catch (e) {
      if (!S.ended) console.warn('refreshWindowSet', TD.i18n.code(ipc.rawErr(e)) || 'error');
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
    await addSub(ipc.listen(ipc.EVENTS.clipboardSyncChanged, (ev) => {
      if (ev && ev.sessionId === sessionId) receiveClipSync(ev.enabled);
    }));
    try { applyClickOnly(localStorage.getItem(CLICK_KEY) === 'true'); } catch (e) { /* Keep the default. */ }
    await addSub(ipc.listen(ipc.EVENTS.uiPreferencesChanged, (p) => adoptPrefs(p, true)));
    await applyPrefs();
    window.addEventListener('focus', () => {
      if (hadBlur) { hadBlur = false; S.staleButtons = true; }
      S.move.last = 0;
      for (const pane of panes.values()) pane.raw = null;
      const now = performance.now();
      if (now - lastFocusPrefsAt >= FOCUS_PREFS_COOLDOWN_MS) {
        lastFocusPrefsAt = now;
        applyPrefs();
      }
      if (S.reconnecting && !S.ended) refreshWindowSet();
    });
    if (!sessionId) { ended(() => ({ title: t('세션 정보가 없습니다'), actions: [closeBtn] })); return; }
    let info = null;
    try { info = await ipc.getSessionInfo(sessionId, S.activeMid); }
    catch (e) {
      // Ownership can change after the native window URL was created.
      try { info = await ipc.getSessionInfo(sessionId, null); } catch (_) { info = null; }
    }
    if (!info) { ended(() => ({ title: t('세션을 찾을 수 없습니다'), actions: [closeBtn] })); return; }
    if (info.state === 'disconnected') { S.info = info; ended(lostSpec); return; }
    adopt(info);
    loadEdgeSnapSetting();
    const noticeReason = TD.layout.showNotice(info.peerId, sessionId);
    if (noticeReason === 'unavailable' || noticeReason === 'changed') preserveSavedLayout = true;
    monitorPosition.connect(info.peerId);
    toolbarTools.connect(info.peerId);
    quick.connect(info.peerId).catch((e) => TD.toast(t('빠른 액션을 불러오지 못했습니다') + ' · ' + ipc.errText(e), 'err'));
    drawCard();
    setDisplay(info.displayState || (mons().length ? 'ready' : 'waitingDisplay'), { uipi: !!info.uipiBlocked, epoch: info.epoch, controllable: info.controllable });
    syncShield(info);
    setTitle();
    syncFullscreen(!!document.fullscreenElement);
    ipc.win.isFullscreen().then(syncFullscreen).catch(() => {});
    applyMode(); renderChip(); renderToolbar();
    if (info.state === 'reconnecting') onSessionState(info);
    await addSub(ipc.listen(ipc.EVENTS.frameReady, (p) => {
      if (document.hidden || !p || p.sessionId !== sessionId) return;
      const pane = p.monitorId != null ? panes.get(p.monitorId) : activePane();
      if (!pane) return;
      stats.eventPulls += 1;
      pullFrame(pane);
    }), true);
    await addSub(ipc.listen(ipc.EVENTS.sessionState, (next) => {
      if (!next || next.sessionId !== sessionId) return;
      // 이 창의 모니터는 이 창이 정함(다른 창의 선택으로 덮어쓰지 않음) · 목록 자체의 변화(추가 · 제거 · 0개)는 즉시 반영
      // The restored connection starts its own display epoch sequence.
      if (S.reconnecting && next.state === 'connected') S.epoch = null;
      if (next.state !== 'disconnected' && Number.isFinite(next.epoch) && next.epoch < S.epoch) return;
      try {
        const before = JSON.stringify(mons().map((m) => m.id));
        const connected = next.state === 'connected';
        const monitors = Array.isArray(next.monitors) && (next.monitors.length || (connected && next.displayState === 'waitingDisplay')) ? next.monitors : S.info.monitors;
        // 병합하면 이전 모드가 사라져 뒤의 재조회가 제어 상실을 알 수 없음 → 병합 전에 판정해 붙여넣기를 기다리던 키까지 폐기.
        // 보기 전용 외의 제어 상실(화면 상태 · 재연결 · 종료 · 화면 가리기)은 아래 setDisplay · syncShield · onSessionState 가 처리
        if (!S.info.viewOnly && next.viewOnly === true) invalidateInput();
        if (typeof next.viewOnly === 'boolean') modeRev += 1;
        S.info = Object.assign({}, S.info, next, { activeMonitorId: S.activeMid, monitors });
        syncCodecState(S.info);
        if (Array.isArray(next.openMonitorIds)) S.openIds = Array.from(new Set(next.openMonitorIds.concat(S.winIds)));
        if (JSON.stringify(mons().map((m) => m.id)) !== before) {
          clearAllHostCursors();
          if (S.winIds.some((x) => !monById(x))) {
            if (S.winIds.length > 1) preserveSavedLayout = true;
            layoutPanes(S.winIds.filter((x) => monById(x)));
          }
          refreshWindowSet();
        } else if (refreshing || pendingWinIds || detaching || (connected && Array.isArray(next.windowMonitors) && next.windowMonitors.length)) refreshWindowSet();
        if (connected && next.displayState) setDisplay(next.displayState, {
          uipi: typeof next.uipiBlocked === 'boolean' ? next.uipiBlocked : undefined,
          epoch: Number.isFinite(next.epoch) ? next.epoch : undefined,
          controllable: typeof next.controllable === 'boolean' ? next.controllable : undefined,
        });
        if (connected) syncShield(next, true);
        applyMode(); renderPanes(); renderToolbar(); renderChip(); if (S.pop === 'q') renderPop(); setTitle();
      } catch (e) {
        if (!S.ended) console.warn('sessionState', TD.i18n.code(ipc.rawErr(e)) || 'error');
      } finally {
        if (!S.ended) onSessionState(next);
      }
    }), true);
    // v1.1: 해상도 결과 · 호스트 화면 가리기 · 호스트의 화면 공유 일시 중지
    await addSub(ipc.listen(ipc.EVENTS.displayModeChanged, onModeEvent));
    await addSub(ipc.listen(ipc.EVENTS.hostCurtainChanged, (c) => {
      if (!c || c.sessionId !== sessionId || S.ended) return;
      adoptCurtain({ active: c.active === true, allowed: c.allowed === true, reason: typeof c.reason === 'string' ? c.reason : null }, 'event');
    }));
    await addSub(ipc.listen(ipc.EVENTS.hostPrivacyChanged, (p) => {
      if (!p || p.sessionId !== sessionId || S.ended) return;
      if (S.reconnecting) { refreshWindowSet(); return; }
      setPrivacy(p.paused === true, p);
    }), true);
    await addSub(ipc.onHostCursorState(onHostCursorState));
    await addSub(ipc.listen(ipc.EVENTS.desktopState, (d) => {
      if (!d || d.sessionId !== sessionId || S.ended || S.reconnecting || (Number.isFinite(d.epoch) && d.epoch < S.epoch)) return;
      if (S.info && d.desktop) S.info.activeDesktop = d.desktop;
      setDisplay(d.displayState, { controllable: d.controllable, uipi: !!d.uipiBlocked, epoch: Number.isFinite(d.epoch) ? d.epoch : undefined });
      if (d.displayState === 'ready' && !mons().length) refreshInfo(false);
      else if (d.displayState === 'ready' && !S.winIds.length) refreshWindowSet();
    }), true);
    await addSub(ipc.listen(ipc.EVENTS.activeMonitors, (p) => {
      if (!p || p.sessionId !== sessionId || !Array.isArray(p.monitorIds)) return;
      const prevOpen = S.openIds.slice();
      S.openIds = p.monitorIds.slice();
      if (p.cause === 'removed' && S.winIds.some((x) => !S.openIds.includes(x))) TD.toast(t('이 모니터가 원격 PC에서 분리되었습니다'), 'warn', { key: 'mon-removed' });
      renderSeg();
      const involuntaryShrink = p.cause === 'removed' || (!detaching && !pendingWinIds && S.openIds.length < prevOpen.length);
      if (involuntaryShrink) preserveSavedLayout = true;
      else if (!detaching && !pendingWinIds && S.winIds.every(id => S.openIds.includes(id))) rememberLayout();
      refreshWindowSet();
    }), true);
    let lastTransferSeq = -1;
    let lastPing = -Infinity;
    const clipButton = $('#b-clip');
    await addSub(ipc.listen(ipc.EVENTS.clipboardTransferred, (c) => {
      if (!c || c.sessionId !== sessionId) return;
      if (c.transferSeq != null) {
        if (c.transferSeq <= lastTransferSeq) return;
        lastTransferSeq = c.transferSeq;
      }
      if (!canTransfer()) return;
      S.clipLast = Object.assign({}, c, { at: Date.now() });
      const now = performance.now();
      if (now - lastPing >= 1500) {
        lastPing = now;
        clipButton.classList.add('ping');
        setTimeout(() => clipButton.classList.remove('ping'), 700);
      }
      if (S.pop === 'clip') renderClip();
    }));
    await addSub(ipc.listen(ipc.EVENTS.fileProgress, fileManager.progress));
    await addSub(ipc.listen(ipc.EVENTS.fileTransferUpdated, fileManager.progress));
    await addSub(ipc.listen(ipc.EVENTS.serviceAlert, (a) => {
      if (!a?.message || (a.sessionId && a.sessionId !== sessionId)) return; // about the connection of another viewer
      TD.toast(ipc.alertText(a), a.level === 'error' ? 'err' : 'warn');
    }));
    fileManager.sync();
    // The initial read and event registration are not atomic.
    await refreshWindowSet();
    if (S.ended) return;
    if (!refreshing && !refreshPending && !pendingWinIds && !detaching) rememberLayout();
    // A saved pin or an explicit user action is the only reason to start expanded.
    focusCanvas();
    for (const p of panes.values()) pullFrame(p);
    scheduleWatchdog(WATCHDOG_FAST_MS);
  }
  /* QA 진단용 읽기 전용 상태 */
  TD.viewerState = () => ({ winIds: S.winIds.slice(), activeMid: S.activeMid, openIds: S.openIds.slice(), reconnecting: S.reconnecting, ended: S.ended, hidden: S.hidden.slice(), clipSync: S.clipSync, clipFilePath: S.clipFilePath, clickOnly: S.clickOnly, files: fileManager.size(), fps: fpsNow(), display: S.display, uipi: S.uipi, snap: S.snap, canInput: !!canInput(), title: S.info ? peerTitle() : '', monitors: mons().map((m) => m.id), manual: fileManager.manual() });
  const baseState = TD.viewerState;
  TD.viewerState = () => Object.assign(baseState(), {
    privacyPaused: S.privacyPaused, pop: S.pop,
    hostCursorBaked: Object.fromEntries(Array.from(panes.entries(), ([mid, p]) => [mid, !!p.hostCursorBaked])),
    hostCursorShape: Object.fromEntries(Array.from(panes.entries(), ([mid, p]) => [mid, p.hostCursorShape || 'default'])),
    activeCodec: S.activeCodec, codecPref: S.codecPref, hevcFallbackLocked: S.hevcFallbackLocked,
    zenMid: isZen() ? S.zenMid : null,
    loupe: loupeCtrl ? { active: loupeCtrl.isActive(), pinned: loupeCtrl.isPinned(), prefs: loupeCtrl.getPrefs() } : null,
    pingMode: S.pingMode,
    ghostPointerEnabled: hostAllowsPing(),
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
  start().catch((e) => {
    const restartBtn = () => h('button', { class: 'btn dlg primary', id: 'start-retry', type: 'button', text: t('다시 시도'), on: { click: () => location.reload() } });
    ended(() => ({ title: t('화면을 준비하지 못했습니다'), sub: ipc.errText(e), actions: [restartBtn, closeBtn] }));
  });
})();

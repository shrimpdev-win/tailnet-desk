/* 독립 원격 뷰어 (v0.4.0) — 100% 풀캔버스 + 초저지연 입력/프레임 풀
 * #b-file (send) · #b-flist(전송 목록 토글 + 진행 건수 배지) · #b-snap(자석 모드) 분리 ·
 *             tailnet://desktop-state → UAC 보류(desktopHeld: 연결 유지 · 픽셀 지움 · 입력 차단) / 0모니터(waitingDisplay: 가상 모니터 추가) ·
 *             uipiBlocked 안내 · 세션의 모니터 목록 변화 즉시 반영 · 원격 VDD 추가/제거 · PC 별칭 제목
 * · 연결 대기 카드: 200ms 뒤 등장(--mat-sheet) · 5s wake / retry · [연결 끊기] 항상
 * · 상단 1줄 프로스트 글래스 툴바 = 화면 · 모니터 · 제어 전부 (이탈 350ms 즉각 수축, 캔버스 클릭 0ms)
 * v0.3
 * · #7 스플릿: .stage > .panes.n1~n4 > .pane[data-mon] — 패널마다 캔버스 · 디코더 · 맞춤/1:1 · norm(e, pane) 가 정확한 monitorId 전송
 *   창의 모니터 집합은 set_window_monitors 로 창을 부수지 않고 바꿈 (§10.5 · 창 레이블 viewer-<sid>-w<n>)
 * · #9 재연결: reconnecting(n/5) 카드는 창을 유지 · 복구되면 토스트 · disconnected 면 [다시 연결] [창 닫기]
 * · #10 FPS: 최근 64프레임 링 버퍼 · 1.2초 넘게 새 프레임이 없으면 "대기" · 목표 FPS 로 상한
 * · #12 툴바 편집(#b-custom) · #14 파일 전송 카드 · #15 클립보드 팝오버 · #5 4개 언어 */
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
    ['split', '#b-split', 'split', '스플릿 보기'], ['popout', '#b-pop', 'popout', '새 창으로 분리'],
    ['quality', '#b-q', 'quality', '화질'], ['scale', '#b-scale', 'scale-fit', '배율'], ['clipboard', '#b-clip', 'clipboard', '클립보드'],
    ['file', '#b-file', 'file-send', '파일 보내기'], ['fileList', '#b-flist', 'history', '파일 목록'], ['magnet', '#b-snap', 'magnet', '자석 모드'],
    ['viewOnly', '#b-mode', 'eye', '보기 전용'], ['fullscreen', '#b-full', 'fullscreen', '전체화면'],
    ['keyframe', '#b-key', 'keyframe', '화면 새로고침'], ['sas', '#b-sas', 'shield', 'Ctrl+Alt+Del'], ['help', '#b-help', 'help', '단축키'],
  ];
  const POPS = { split: ['#b-split', '#split-pop'], popout: ['#b-pop', '#popout-pop'], vdd: ['#b-vadd', '#vdd-pop'], q: ['#b-q', '#pop'], help: ['#b-help', '#hpop'], clip: ['#b-clip', '#clpop'], custom: ['#b-custom', '#cpop'] };
  const MOVE_INTERVAL_MS = 8; // ~120Hz 마우스 이동 스로틀
  const RETRACT_MS = 350; // 영역 이탈 → 수축 시작 (페이드 140ms 포함 총 ≤ 490ms)
  const FIRST_PEEK_MS = 1500;
  const IDLE_MS = 1200; // 새 프레임이 없으면 "대기"
  const FT_N = 64; // FPS 링 버퍼
  const RECONNECT_KEY = 'td.reconnect';
  const S = {
    info: null, winIds: [], activeMid: midParam != null && /^\d+$/.test(midParam) ? Number(midParam) : null, openIds: [],
    scale: 'fit', ended: false, reconnecting: false, gotFrame: false,
    ft: new Float64Array(FT_N), fti: 0, lastFrameAt: 0, path: null, latency: null,
    inputGen: 0, pressed: new Set(), buttons: new Map(), pop: null,
    move: { last: 0, timer: null, queued: null },
    hidden: TD.DEFAULT_HIDDEN, clipSync: true, clipBusy: false, clipLast: null, cardSpec: null, keyAsked: 0,
    clickOnly: false, clickOnlyBusy: false,
    // v0.4
    desktop: null, frameGen: 0, controllable: true,
    display: 'ready', uipi: false, epoch: 0, aliases: {}, snap: true, snapBusy: false, vddBusy: false, vddPreset: '1080p',
  };
  /* §11.4 별칭 우선 제목 (원래 이름은 툴팁) */
  const peerTitle = () => { if (!S.info) return ''; const a = S.aliases[S.info.peerId]; return TD.safeDisplay(typeof a === 'string' && a.trim() ? a.trim() : S.info.peerName); };
  // QA/진단용 읽기 전용 카운터
  const stats = { eventPulls: 0, rafPulls: 0, framesDrawn: 0, movesSent: 0, lastRetractMs: null, localShortcuts: 0, lastMove: null };
  TD.viewerStats = stats;

  /* ---------- 상태 카드: 대기(200ms 뒤 등장) · 재연결 · 종료 · 오류 — spec 함수로 그려 언어를 바꾸면 다시 그림 ---------- */
  let waitTimer;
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
    $('#card-title').textContent = o.title;
    $('#card-sub').textContent = o.sub || '';
    $('#card-sub').hidden = !o.sub;
    $('#card-hint').textContent = o.hint || '';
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
  const OV = { open: true, t: null, peek: null, inside: false, kb: false, leaveAt: 0, block: false };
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
  const ovHeld = () => !!S.pop || !!ov.querySelector(':focus-visible') || (OV.kb && ov.contains(document.activeElement)) || TD.dialogOpen();
  function ovTry() {
    OV.t = null;
    if (S.clickOnly || toolbarTools.pinned() || toolbarTools.dragging() || OV.inside || ovHeld()) { OV.leaveAt = 0; return; }
    setOv(false);
  }
  function ovRecheck() { if (OV.open && !OV.inside) ovLeave(); }
  function ovSnapClose() { clearTimeout(OV.peek); clearTimeout(OV.t); OV.t = null; OV.leaveAt = 0; if (OV.open) setOv(false, true); }
  function toggleToolbar(keyboard) {
    if (OV.open) { OV.block = true; ovSnapClose(); return; }
    OV.kb = keyboard;
    ovEnter();
    if (keyboard) tb.querySelector('.ib:not([hidden])')?.focus();
  }
  // 이동은 "영역 안↔밖 전환" 순간만 처리 — 원격 화면에서 계속 움직여도 타이머를 연장하지 않음
  document.addEventListener('pointermove', (e) => {
    if (S.clickOnly || paneDrag || drag || toolbarTools.dragging() || picker.active() || TD.monitorMenu.active()) return;
    const inside = (toolbarTools.nearTop() && e.clientY < 48) || ov.contains(e.target);
    if (!inside) OV.block = false;
    if (inside === OV.inside) return;
    OV.inside = inside;
    if (inside) { if (!OV.block) ovEnter(); } else ovLeave();
  }, { passive: true });
  document.documentElement.addEventListener('pointerleave', () => { OV.inside = false; OV.block = false; ovLeave(); });
  ov.addEventListener('pointerdown', () => clearTimeout(OV.peek), true);
  ov.addEventListener('focusout', () => setTimeout(() => { if (!ov.contains(document.activeElement)) { OV.kb = false; ovRecheck(); } }, 0));
  ov.addEventListener('keydown', (e) => {
    if (e.key === 'Escape') {
      e.preventDefault(); e.stopPropagation();
      if (!S.clickOnly && S.pop) { const back = $(POPS[S.pop][0]); setPop(null); back.focus(); } else ovSnapClose();
    } else if ((e.key === 'ArrowRight' || e.key === 'ArrowLeft') && tb.contains(document.activeElement)) {
      const items = Array.from(tb.querySelectorAll('.ib, .chip, .mseg button')).filter((x) => !x.disabled && x.offsetParent !== null);
      const i = items.indexOf(document.activeElement);
      if (i < 0) return;
      e.preventDefault();
      items[(i + (e.key === 'ArrowRight' ? 1 : items.length - 1)) % items.length].focus();
    }
  });

  const hpop = $('#hpop'), clpop = $('#clpop'), cpop = $('#cpop');
  function setPop(kind) {
    if (kind) dropHeld();
    S.pop = kind;
    for (const [k, [btn, box]] of Object.entries(POPS)) {
      $(btn).setAttribute('aria-expanded', String(kind === k));
      $(box).hidden = kind !== k;
    }
    if (!kind) { toolbarTools.refresh(); ovRecheck(); return; }
    if (kind === 'q') renderPop();
    else if (kind === 'help') renderHelp();
    else if (kind === 'clip') renderClip();
    else if (kind === 'custom') renderCustom();
    else if (kind === 'split') renderSplit();
    else if (kind === 'popout') renderPopout();
    else if (kind === 'vdd') renderVdd();
    ovEnter();
    toolbarTools.refresh();
    const first = $(POPS[kind][1]).querySelector('[aria-checked="true"], button:not(:disabled)');
    if (first && OV.kb) first.focus();
  }
  const togglePop = (k) => () => setPop(S.pop === k ? null : k);
  $('#b-help').addEventListener('click', togglePop('help'));
  $('#b-q').addEventListener('click', togglePop('q'));
  $('#b-custom').addEventListener('click', togglePop('custom'));
  function renderHelp() { hpop.replaceChildren(h('strong', { class: 'gp-t', text: t('단축키') }), TD.guide.viewerKeys(quick.moveShortcut())); }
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
    const [btn, box] = POPS[S.pop];
    if (!$(btn).contains(e.target) && !$(box).contains(e.target)) setPop(null);
  });
  ov.addEventListener('keydown', (e) => {
    if (!['vdd', 'popout', 'split'].includes(S.pop) || !['ArrowDown', 'ArrowUp'].includes(e.key)) return;
    const items = Array.from($(POPS[S.pop][1]).querySelectorAll('button:enabled'));
    if (!items.length) return;
    e.preventDefault();
    const i = items.indexOf(document.activeElement);
    items[(i + (e.key === 'ArrowDown' ? 1 : i < 0 ? 0 : -1) + items.length) % items.length].focus();
  });

  /* ---------- #12 툴바 편집 ---------- */
  function applyHidden(list) {
    S.hidden = (Array.isArray(list) ? list : TD.DEFAULT_HIDDEN).filter((x) => ITEMS.some((it) => it[0] === x));
    for (const [id, sel] of ITEMS) $(sel).hidden = S.hidden.includes(id);
    // 빈 묶음 앞 구분선 숨김
    let any = false;
    for (const el of Array.from(tb.children)) {
      if (el.classList.contains('tsep')) { el.hidden = !any; any = false; continue; }
      if (!el.hidden) any = true;
    }
    if (S.pop && $(POPS[S.pop][0]).hidden) setPop(null);
    if (S.pop === 'custom') renderCustom();
  }
  async function saveHidden(list) {
    const prev = S.hidden.slice();
    applyHidden(list);
    try { const r = await ipc.updateViewerToolbar(S.hidden); if (r && Array.isArray(r.hiddenToolbarItems)) applyHidden(r.hiddenToolbarItems); }
    catch (e) { applyHidden(prev); TD.toast(t('툴바 설정을 저장하지 못했습니다') + ' · ' + ipc.errText(e), 'err', { key: 'toolbar' }); }
  }
  function syncClickSwitch() {
    const button = $('#custom-click-only', cpop);
    if (!button) return;
    button.setAttribute('aria-checked', String(S.clickOnly));
    button.setAttribute('aria-disabled', String(S.clickOnlyBusy));
    button.setAttribute('aria-busy', String(S.clickOnlyBusy));
  }
  function renderCustom() {
    const clickLabel = t('클릭으로만 툴바 열기');
    // Keep interactive nodes mounted across preference broadcasts and language changes.
    let clickSwitch = $('#custom-click-only', cpop);
    if (!clickSwitch) {
      clickSwitch = TD.switchBtn(S.clickOnly, clickLabel, setClickOnly, { id: 'custom-click-only' });
      clickSwitch.setAttribute('aria-describedby', 'click-only-desc');
      const list = h('div', { class: 'cp-list', attrs: { role: 'group' } }, ITEMS.map(([id, , icon]) =>
        h('button', { type: 'button', class: 'cp-it', data: { v: id }, attrs: { role: 'checkbox' },
          on: { click: () => saveHidden(S.hidden.includes(id) ? S.hidden.filter(x => x !== id) : S.hidden.concat(id)) } },
        [h('span', { class: 'cbox', attrs: { 'aria-hidden': 'true' } }), TD.icon(icon, true), h('span', { class: 'ell' })])
      ));
      cpop.append(
        h('div', { class: 'pp-h' }, [h('strong')]),
        h('div', { class: 'cp-mode' }, [
          h('div', {}, [h('strong'), h('p', { id: 'click-only-desc' })]), clickSwitch,
        ]),
        list,
        h('p', { class: 'pp-note' }),
        h('div', { class: 'pp-f' }, [h('button', { class: 'btn ghost sm', type: 'button', on: { click: () => saveHidden(TD.DEFAULT_HIDDEN) } })]),
      );
    }
    syncClickSwitch();
    clickSwitch.setAttribute('aria-label', clickLabel);
    $('.pp-h strong', cpop).textContent = t('툴바 편집');
    $('.cp-mode strong', cpop).textContent = clickLabel;
    $('#click-only-desc', cpop).textContent = t('마우스를 올려도 열리지 않고 상단 막대를 눌러야 열립니다');
    $('.cp-list', cpop).setAttribute('aria-label', t('툴바에 표시할 버튼'));
    cpop.querySelectorAll('.cp-it').forEach((button, i) => {
      const [id, , , label] = ITEMS[i];
      button.setAttribute('aria-checked', String(!S.hidden.includes(id)));
      $('.ell', button).textContent = label === 'Ctrl+Alt+Del' ? label : t(label);
    });
    $('.pp-note', cpop).textContent = t('상태 · 모니터 · 편집 · 끊기는 항상 표시됩니다');
    const reset = $('.pp-f button', cpop);
    reset.textContent = t('기본값 복원');
    const defaults = S.hidden.length === TD.DEFAULT_HIDDEN.length && TD.DEFAULT_HIDDEN.every(id => S.hidden.includes(id));
    if (defaults && document.activeElement === reset) clickSwitch.focus({ preventScroll: true });
    reset.disabled = defaults;
    toolbarTools.settings(cpop);
  }
  cpop.addEventListener('keydown', (e) => {
    if (e.key !== 'ArrowDown' && e.key !== 'ArrowUp') return;
    const items = Array.from(cpop.querySelectorAll('.cp-it'));
    const i = items.indexOf(document.activeElement); if (i < 0) return;
    e.preventDefault();
    items[(i + (e.key === 'ArrowDown' ? 1 : items.length - 1)) % items.length].focus();
  });

  /* ---------- #15 클립보드 팝오버 (Rust 가 로컬 클립보드를 직접 읽고 씀 — navigator.clipboard 0건) ---------- */
  const fmtSize = (b) => (b >= 1073741824 ? (b / 1073741824).toFixed(1) + ' GB' : b >= 1048576 ? (b / 1048576).toFixed(b >= 10485760 ? 0 : 1) + ' MB' : b >= 1024 ? Math.max(1, Math.round(b / 1024)) + ' KB' : b + ' B');
  function clipSummary(c) {
    if (!c) return '';
    const what = c.kind === 'image' ? t('이미지 {w}×{h}', { w: c.width || '?', h: c.height || '?' }) + ' · ' + fmtSize(c.bytes || 0) : t('텍스트') + ' · ' + fmtSize(c.bytes || 0) + (c.preview ? ' · “' + String(c.preview).slice(0, 40) + '”' : '');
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
  setInterval(() => { if (S.pop === 'clip' && S.clipLast) { const a = clpop.querySelector('.pp-ago'); if (a) a.textContent = ago(S.clipLast.at); } }, 5000);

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
    const pane = { mid, el, canvas: cv, ctx: cv.getContext('2d', { alpha: false }), tag, more, badge, h264: null, gotFrame: false, pulling: false, pendingPull: false, failures: 0 };
    bindPane(pane);
    bindPaneTag(pane);
    return pane;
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
        for (const p of panes.values()) { clearPane(p); p.el.remove(); }
        panes.clear(); S.winIds = []; S.gotFrame = false; installLayout(); stage.classList.remove('split');
      }
      return;
    }
    for (const [mid, p] of panes) if (!want.includes(mid)) { if (p.h264) p.h264.close(); p.el.remove(); panes.delete(mid); }
    for (const mid of want) if (!panes.has(mid)) { panes.set(mid, makePane(mid)); requestKey(true); }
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
      const tip = isSplit() ? t('드래그해 순서 변경 · 더블클릭으로 주 영역과 교체') : t('모니터 메뉴');
      p.badge.hidden = mons().length < 2;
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
    renderPanes(); renderSeg(); renderMoveButton(); setTitle();
  }
  const ghost = $('#pane-drag-ghost');
  let paneDrag = null;
  let orderRevision = 0;
  function reorder(ids, active, offerUndo = true) {
    if (pendingWinIds || detaching || drag || S.ended || S.reconnecting || ids.length !== S.winIds.length ||
        !S.winIds.every(id => ids.includes(id)) || ids.every((id, i) => S.winIds[i] === id)) return;
    const old = S.winIds, wasActive = S.activeMid, revision = ++orderRevision;
    // Move existing nodes. No new streams, canvases or divider handles.
    const end = panesEl.querySelector('.split-sash');
    for (const id of ids) panesEl.insertBefore(panes.get(id).el, end);
    S.winIds = ids;
    TD.layout.place(S.info.peerId, mons(), ids);
    S.activeMid = active;
    saveSplit(); rememberLayout(); renderPanes(); renderSeg(); setTitle();
    focusCanvas();
    if (offerUndo) TD.toast(t('화면 순서를 변경했습니다'), 'ok', { key: 'reorder', action: {
      label: t('실행 취소'), run: () => { if (revision === orderRevision) reorder(old, wasActive, false); },
    } });
  }
  function swapPaneSlots(from, to, edge = 'swap') {
    reorder(TD.layout.rearrange(S.winIds, from, to, edge), from);
  }
  function cancelPaneDrag() {
    const d = paneDrag;
    if (!d) return;
    paneDrag = null;
    d.source.el.classList.remove('drag-source');
    d.target?.classList.remove('drop-target');
    d.target?.removeAttribute('data-drop');
    d.target?.removeAttribute('data-edge');
    ghost.hidden = true;
    ghost.replaceChildren();
    const tag = d.source.tag;
    if (tag.hasPointerCapture(d.id)) tag.releasePointerCapture(d.id);
  }
  function movePaneDrag(e) {
    const d = paneDrag;
    if (!d || d.id !== e.pointerId) return;
    e.stopPropagation();
    if (!d.moving) {
      if (Math.hypot(e.clientX - d.x, e.clientY - d.y) < 6) return;
      d.moving = true;
      TD.tooltip.hide();
      d.source.el.classList.add('drag-source');
      ghost.replaceChildren(TD.icon('grip', true), d.source.tag.textContent);
      ghost.hidden = false;
    }
    ghost.style.setProperty('--drag-x', e.clientX + 'px');
    ghost.style.setProperty('--drag-y', e.clientY + 'px');
    const hit = document.elementFromPoint(e.clientX, e.clientY)?.closest('.pane');
    const target = hit && hit !== d.source.el && hit.parentElement === panesEl ? hit : null;
    const edge = target && TD.layout.zone(target.getBoundingClientRect(), e.clientX, e.clientY);
    if (d.target === target && d.edge === edge) return;
    d.target?.classList.remove('drop-target');
    d.target?.removeAttribute('data-drop');
    d.target?.removeAttribute('data-edge');
    d.edge = edge;
    d.target = target;
    if (target) {
      target.dataset.edge = edge;
      target.dataset.drop = t(edge === 'swap' ? '서로 교환' : edge === 'left' || edge === 'top' ? '앞에 넣기' : '뒤에 넣기');
      target.classList.add('drop-target');
    }
  }
  function openPaneMenu(p) {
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
    }
    TD.monitorMenu.open(p.more, monName(monById(id)), menu, e => K.swallow.add(resolveCode(e)));
  }
  function bindPaneTag(p) {
    const tag = p.tag;
    tag.addEventListener('pointerdown', e => {
      e.stopPropagation(); e.preventDefault();
      if (!isSplit() || !e.isPrimary || e.button !== 0 || drag || paneDrag || pendingWinIds || detaching || S.buttons.size) return;
      dropHeld();
      clearTimeout(S.move.timer); S.move.timer = null; S.move.queued = null;
      setPop(null);
      tag.setPointerCapture(e.pointerId);
      paneDrag = { source: p, id: e.pointerId, x: e.clientX, y: e.clientY, moving: false, target: null };
    });
    tag.addEventListener('pointermove', movePaneDrag);
    tag.addEventListener('pointerup', e => {
      if (paneDrag?.id !== e.pointerId || paneDrag.source !== p) return;
      movePaneDrag(e);
      const { target, moving, edge } = paneDrag;
      cancelPaneDrag();
      if (target) swapPaneSlots(p.mid, Number(target.dataset.mon), edge);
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
      if (!isSplit()) openPaneMenu(p);
      else if (!e.detail) { setActive(p.mid); focusCanvas(); }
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
  // Handle Escape before a tooltip or a focused separator consumes it.
  window.addEventListener('keydown', e => {
    if (e.key !== 'Escape' || TD.dialogOpen() || TD.monitorMenu.active() || picker.active() || toolbarTools.dragging()) return;
    if (paneDrag) cancelPaneDrag();
    else if (S.clickOnly && OV.open && !drag && !fcard.contains(e.target) && !$('#qa-dock').contains(e.target)) ovSnapClose();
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
    seg.setAttribute('aria-label', split ? t('스플릿에 넣을 모니터') : t('모니터 전환 (Ctrl+Alt+M)'));
    const focused = seg.contains(document.activeElement) ? document.activeElement.dataset.mid : null;
    seg.replaceChildren(...ms.map((m) => {
      const lbl = monLabel(m), away = elsewhere(m.id), mine = targetIds().includes(m.id);
      const details = [monName(m), m.width + '×' + m.height, t(m.isPrimary ? '주 모니터' : '보조 모니터')];
      if (m.isVirtual) details.push(t(S.info.managedVirtualIds?.includes(m.id) ? 'TailnetDesk 관리' : '관리 대상 아님'));
      if (away) details.push(t('다른 창에 열림'));
      const name = details.join(' · ');
      const tip = name + (split && !away ? '\n' + t(mine ? '누르면 스플릿에서 뺌' : '누르면 스플릿에 추가') : '');
      const attrs = split ? { 'aria-pressed': String(mine) } : { role: 'radio', 'aria-checked': String(m.id === S.activeMid) };
      Object.assign(attrs, { 'aria-label': name, 'data-tip': tip, 'data-tip-pos': 'bottom' });
      return h('button', { type: 'button', disabled: detaching || (split && away), class: (away ? 'away' : '') + (split && m.id === S.activeMid ? ' cur' : ''), text: lbl, data: { mid: m.id }, attrs, on: { click: () => pickMonitor(m.id) } });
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
    if (S.reconnecting) return t('재연결 중');
    if (S.vddBusy) return t('처리 중…');
    const reason = S.info?.vddUnavailableReason;
    return t(Object.hasOwn(VDD_REASONS, reason) ? VDD_REASONS[reason] : '지금은 가상 모니터를 추가할 수 없습니다');
  }
  const vddLive = () => S.info && !S.ended && !S.reconnecting && !S.info.viewOnly && !S.vddBusy && S.display !== 'desktopHeld';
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
      renderSeg(); renderMoveButton(); quick.sync();
      if (refreshPending) refreshWindowSet();
    });
  }
  async function applyMonitors(ids) {
    if (S.ended || S.reconnecting || ids.some(id => !monById(id))) return false;
    const before = S.winIds.slice();
    await releaseAll();
    try {
      const applied = await ipc.setWindowMonitors(sessionId, ids, before);
      if (S.ended) return false;
      const actual = Array.isArray(applied) && applied.length ? applied : ids;
      layoutPanes([...ids.filter(id => actual.includes(id)), ...actual]);
    } catch (e) {
      // 구버전 백엔드(set_window_monitors 없음): 단일 모니터 전환만 selectMonitor 로
      if (ids.length === 1 && /not found|unknown command/i.test(ipc.rawErr(e))) {
        if (!(await control({ kind: 'selectMonitor', monitorId: ids[0] }))) return false;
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
  /* Ctrl+Alt+Shift+1~4: 스플릿이면 그 패널을 키보드 대상으로(없으면 추가), 아니면 전환 */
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
      ['grid-2x2', '2×2 격자', '2 × 2', { x: 50, y: 50 }],
    ],
    4: [
      ['grid-2x2', '2×2 격자', '2 × 2', { x: 50, y: 50 }],
      ['hero-left-4', '좌 1 / 우 3단', '1 / (1/1/1)', { x: 60, y1: 100 / 3, y2: 200 / 3 }],
        ['hero-right-4', '좌 3단 / 우 1', '(1/1/1) / 1', { x: 40, y1: 100 / 3, y2: 200 / 3 }],
        ['film-4', '아래 필름 띠', '3:1', { y: 75, x1: 100 / 3, x2: 200 / 3 }],
      ['hero-top-4', '상 1 / 하 3열', '1 / 3', { y: 60, x1: 100 / 3, x2: 200 / 3 }],
      ['cols-4', '가로 4열', '1:1:1:1', { x1: 25, x2: 50, x3: 75 }],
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
  function trackBounds(axis, count) {
    const length = Math.max(1, axis === 'x' ? panesEl.clientWidth : panesEl.clientHeight);
    const minPane = Math.min(140, Math.max(0, (length - 4 * count) / (count + 1)));
    return { edge: (minPane + 2) * 100 / length, gap: (minPane + 4) * 100 / length };
  }
  function clampBoundary(key, value, offsets = ratios) {
    const keys = axes(key[0]), i = keys.indexOf(key);
    const { edge, gap } = trackBounds(key[0], keys.length);
    const left = i ? offsets[keys[i - 1]] + gap : edge;
    const right = i < keys.length - 1 ? offsets[keys[i + 1]] - gap : 100 - edge;
    return Math.max(15, left, Math.min(85, right, value));
  }
  function paintRatios() {
    if (!template) return;
    for (const axis of ['x', 'y']) {
      const keys = axes(axis);
      const { edge, gap } = trackBounds(axis, keys.length);
      // Project all boundaries into the available space after a resize.
      keys.forEach((k, i) => {
        ratios[k] = Math.min(100 - edge - gap * (keys.length - 1 - i), Math.max(edge + gap * i, ratios[k]));
      });
      for (const k of keys) {
        const v = ratios[k] = clampBoundary(k, ratios[k]);
        if (Math.abs(template[3][k] - v) < 0.0001) panesEl.style.removeProperty('--split-' + k);
        else panesEl.style.setProperty('--split-' + k, v + '%');
        const handle = panesEl.querySelector('[data-axis="' + k + '"]');
        handle.setAttribute('aria-valuemin', String(Math.round(clampBoundary(k, 0))));
        handle.setAttribute('aria-valuemax', String(Math.round(clampBoundary(k, 100))));
        handle.setAttribute('aria-valuenow', String(Math.round(v)));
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
      if (e.ctrlKey && e.altKey && e.code === 'Home') return;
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
  function installLayout(choice) {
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
    ratios = { ...template[3] };
    for (const [index, k] of Object.keys(ratios).entries()) {
      const v = saved?.ratios?.[k];
      if (!choice && template[0] === saved?.template && Number.isFinite(v)) ratios[k] = v;
      panesEl.append(makeSash(k, index));
    }
    paintRatios(); saveSplit();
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
    const controls = [
      h('button', { class: 'btn ghost sm', type: 'button', data: { v: 'layout-reset' }, text: t('배치 초기화'),
        on: { click: () => {
          TD.layout.reset(S.info.peerId, mons());
          orderRevision++;
          layoutPanes(splitOrder(S.winIds)); rememberLayout(); renderSeg(); setTitle();
        } } }),
      h('button', { class: 'btn ghost sm', type: 'button', data: { v: 'reset' }, text: t('비율 초기화'),
        on: { click: () => { installLayout(template); renderSplit(); } } }),
      h('button', { class: 'btn sm', type: 'button', data: { v: 'end' }, text: t('스플릿 끝내기'),
        on: { click: async () => { if (await setMonitors([S.activeMid])) { setPop(null); focusCanvas(); } } } }),
    ];
    updateChoices(box, [
      h('div', { class: 'split-heading' }, [h('strong', { text: t('배치 변경') }),
        TD.ib('close', t('닫기'), () => { setPop(null); focusCanvas(); })]),
      h('div', { class: 'split-options' }, choices),
      h('div', { class: 'split-line' }, [h('span', { text: t('스플릿에 넣을 모니터') }), h('div', { class: 'split-slots' }, slots)]),
      h('div', { class: 'split-line' }, [h('span', { text: t('칸 순서') + ' · ' + S.winIds.map(id => monLabel(monById(id))).join(' → ') }), rotate]),
      ...(isSplit() ? [h('div', { class: 'split-footer' }, controls)] : []),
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
      (next || $(POPS[S.pop][0])).focus({ preventScroll: true });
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
  const canTransfer = () => S.display === 'ready' && S.info?.activeDesktop === 'default';
  const transferHint = (fallback) => t(S.display === 'ready' && !canTransfer()
    ? '보안 화면에서는 파일과 클립보드 전송이 일시 중지됩니다' : fallback);
  function renderToolbar() {
    const i = S.info; if (!i) return;
    picker.check();
    renderMoveButton();
    const caps = Array.isArray(i.capabilities) ? i.capabilities : [];
    const sas = caps.includes('desktopState') || caps.includes('sendSas');
    setDisabled($('#b-sas'), i.viewOnly || !sas, !sas ? t('Ctrl+Alt+Del · 이 PC 미지원') : t('Ctrl+Alt+Del · 보기 전용'), 'Ctrl+Alt+Del');
    const held = !canTransfer();
    setDisabled($('#b-file'), !canFile(), sendBlock(), t('파일 보내기'));
    syncClipBtn();
    if (held && S.pop === 'clip') setPop(null);
    renderFlistBtn();
    syncSnapBtn();
    const mode = $('#b-mode');
    mode.setAttribute('aria-pressed', String(i.viewOnly));
    mode.dataset.tip = i.viewOnly ? t('보기 전용 켜짐') : t('보기 전용');
    const sc = $('#b-scale');
    sc.setAttribute('aria-pressed', String(S.scale === 'actual'));
    TD.setIcon(sc, S.scale === 'actual' ? 'scale-actual' : 'scale-fit');
    sc.dataset.tip = S.scale === 'actual' ? t('원본 1:1') : t('창에 맞춤');
    const m = monById(S.activeMid);
    const nm = peerTitle() !== TD.safeDisplay(i.peerName) ? peerTitle() + ' (' + TD.safeDisplay(i.peerName) + ')' : TD.safeDisplay(i.peerName);
    $('#chip').dataset.tip = `${nm} · ${i.peerIp}\n${m ? m.name + ' ' + m.width + '×' + m.height : ''}${desktopLabel(i.activeDesktop) ? ' · ' + desktopLabel(i.activeDesktop) : ''}`;
    renderSeg();
    renderPop();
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
  function renderChip() {
    quick.sync();
    const i = S.info;
    $('#c-name').textContent = i ? peerTitle() : t('연결 중');
    const kind = S.path || 'unknown';
    $('#c-dot').className = 'dot ' + (S.ended ? 'err' : S.reconnecting ? 'warn' : kind === 'direct' ? 'ok' : kind === 'derp' ? 'vio' : '');
    $('#c-ms').textContent = S.ended ? t('종료') : S.reconnecting ? t('재연결 중') : S.latency != null ? S.latency + 'ms' : '—';
    const fpsEl = $('#c-fps');
    const idle = !S.ended && !S.reconnecting && S.gotFrame && performance.now() - S.lastFrameAt > IDLE_MS;
    const uac = i?.activeDesktop === 'winlogon' && canInput();
    fpsEl.classList.toggle('uac', uac);
    fpsEl.classList.toggle('idle', idle && !uac);
    fpsEl.textContent = S.ended || S.reconnecting ? '' : S.display === 'desktopHeld' ? t('보안 화면') : S.display === 'waitingDisplay' ? t('화면 없음') : i && i.activeDesktop === 'winlogon' ? (uac ? t('UAC 제어') : t('잠금')) : idle ? t('대기') : fpsNow() + 'fps';
    fpsEl.dataset.tip = uac ? t('UAC 보안 화면 제어') : t('화면 변화가 있을 때만 프레임을 전송합니다 · 대기는 정상입니다');
  }
  function setTitle() {
    if (!S.info) return;
    const m = monById(S.activeMid);
    const where = isSplit() ? ' · ' + t('모니터 {n}', { n: S.winIds.map((id) => monLabel(monById(id))).join('+') }) : m && mons().length > 1 ? ' · ' + monName(m) : '';
    ipc.win.setTitle(`${peerTitle()}${where} — TailnetDesk`);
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
  function setScale(v) {
    S.scale = v;
    stage.classList.toggle('fit', v === 'fit');
    stage.classList.toggle('actual', v === 'actual');
    renderToolbar();
  }
  $('#b-scale').addEventListener('click', () => setScale(S.scale === 'fit' ? 'actual' : 'fit'));
  $('#b-sas').addEventListener('click', guardDisabled($('#b-sas'), () => control({ kind: 'sendSas' }, t('Ctrl+Alt+Del 전송'))));
  $('#b-key').addEventListener('click', () => control({ kind: 'requestKeyframe' }, t('화면을 다시 받습니다')));
  $('#b-mode').addEventListener('click', async () => {
    const next = !S.info.viewOnly;
    if (next) await releaseAll();
    if (await control({ kind: 'setViewOnly', viewOnly: next }, next ? t('보기 전용') : t('조작 모드'))) { S.info.viewOnly = next; applyMode(); renderToolbar(); }
  });
  $('#b-full').addEventListener('click', async () => {
    const on = !(await ipc.win.isFullscreen());
    await ipc.win.setFullscreen(on);
    syncFullscreen(on);
  });
  function syncFullscreen(on) {
    const b = $('#b-full');
    b.setAttribute('aria-pressed', String(on));
    TD.setIcon(b, on ? 'fullscreen-exit' : 'fullscreen');
    b.dataset.tip = on ? t('전체화면 끝내기') : t('전체화면');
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
    cancelPaneDrag();
    S.reconnecting = false;
    invalidateInput();
    for (const p of panes.values()) if (p.h264) { p.h264.close(); p.h264 = null; }
    setPop(null);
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
      renderToolbar(); syncTransfers();
      quick.reload();
      // Clear any already delivered presses before accepting input on the recovered connection.
      releaseAll();
      if (S.display !== 'ready') applyDisplay(); else if (S.gotFrame) card(null); else waitCard();
      requestKey(true);
      renderChip();
      TD.toast(t('연결이 복구되었습니다'), 'ok', { key: 'recovered' });
    } else {
      ended(lostSpec);
    }
  }

  const canInput = () => S.info && !S.info.viewOnly && !S.ended && !S.reconnecting && !awaitingSnapshot && !recoverySelection && S.controllable &&
    !S.uipi && S.gotFrame && S.display === 'ready' && !pendingWinIds && !detaching;
  function actionBlock() {
    if (S.info?.viewOnly) return '보기 전용';
    if (S.info?.activeDesktop !== 'default' || !canInput() || !activePane()?.gotFrame) return '지금은 빠른 액션을 실행할 수 없습니다';
    return S.info.capabilities?.includes('quickActionChord') ? '' : '이 PC는 빠른 액션을 지원하지 않습니다';
  }
  function moveBlock(id = S.activeMid) {
    if (S.info?.viewOnly) return t('보기 전용');
    if (mons().length < 2) return t('옮길 다른 모니터가 없습니다');
    if (!S.info?.capabilities?.includes('moveWindow')) return t('이 PC는 창 옮기기를 지원하지 않습니다');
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
    const reason = moveBlock();
    const tip = t('창 옮기기') + (shortcut ? ' · ' + shortcut : '');
    setDisabled($('#b-move'), !!reason, reason, tip);
    $('#b-move').setAttribute('aria-label', tip);
  }
  $('#b-move').addEventListener('click', () => showWindowMove());
  const toolbarTools = TD.viewerTools.create({
    toggle: toggleToolbar, open: () => OV.open, reveal: ovEnter, closePop: () => setPop(null), focus: focusCanvas,
    canDrag: () => !S.buttons.size && !paneDrag && !drag && !picker.active() && !TD.monitorMenu.active() && !TD.dialogOpen(),
    prepare() {
      clearTimeout(OV.peek); clearTimeout(OV.t); OV.t = null; OV.leaveAt = 0;
      TD.tooltip.hide(); dropHeld();
      if (S.pressed.size) releaseAll();
    },
  });
  const quick = TD.quick.create({
    peerName: peerTitle, moveBlock: () => moveBlock(), moveWindow: () => showWindowMove(),
    onMoveShortcut: display => { renderMoveButton(display || ''); if (S.pop === 'help') renderHelp(); },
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
  function applyDisplay() {
    stage.classList.toggle('held', S.display !== 'ready');
    if (S.ended || S.reconnecting) return;
    if (S.display === 'desktopHeld') card(heldSpec);
    else if (S.display === 'waitingDisplay') card(noDisplaySpec);
    else if (S.cardSpec === heldSpec || S.cardSpec === noDisplaySpec) { if (S.gotFrame) card(null); else waitCard(); }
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
    if (!fcard.hidden) renderCard();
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
    renderToolbar(); setTitle();
    if (announce && S.display === 'waitingDisplay') TD.toast(t('아직 원격 PC에 모니터가 없습니다'), 'warn', { key: 'recheck' });
  }

  /* ---------- #14 파일 전송 카드: 불투명 카드 · 방향 · 이름 · 크기 · 진행 · [폴더 열기] [경로 복사] ---------- */
  const F = { list: [], byId: new Map(), hideT: 0, fadeT: 0, hover: false, manual: false };
  const fcard = $('#fcard'), drop = $('#drop');
  const acceptsDrops = () => !TD.dialogOpen() && !picker.active() && !TD.monitorMenu.active();
  const canFile = () => S.info && !S.ended && !S.reconnecting && !S.info.viewOnly && canTransfer() && Array.isArray(S.info.capabilities) && S.info.capabilities.includes('fileTransfer');
  const activeState = (st) => st === 'transferring' || st === 'queued' || st === 'hashing' || st === 'offered';
  function sendBlock() {
    if (S.info?.viewOnly) return t('파일 보내기 · 보기 전용');
    if (!canTransfer()) return transferHint('파일 보내기 · 원격 화면 대기 중');
    return t('파일 보내기 · 이 PC 미지원');
  }
  async function sendFiles(paths) {
    if (!paths.length) return;
    if (!canFile()) { TD.toast(sendBlock(), 'warn', { key: 'file-deny' }); return; }
    for (const p of paths.slice(0, 8)) {
      if (!canFile()) break;
      try { upsertFile(await ipc.sendFileToPeer(sessionId, p)); }
      catch (e) { TD.toast(t('파일 보내기 실패') + ' · ' + ipc.errText(e), 'err', { key: 'file-fail' }); }
    }
  }
  function upsertFile(x, quiet) {
    if (!x || x.sessionId !== sessionId) return;
    let rec = F.byId.get(x.transferId);
    if (rec && rec.state === x.state && rec.sent === x.bytesSent && rec.bps === x.bytesPerSec &&
        rec.total === x.totalBytes && rec.name === (x.savedName || x.fileName) && rec.error === (x.error || null)) return;
    if (!rec) { rec = { id: x.transferId }; F.byId.set(x.transferId, rec); F.list.unshift(rec); }
    const prevState = rec.state;
    Object.assign(rec, { name: x.savedName || x.fileName, fileName: x.fileName, dir: x.direction || 'send', total: x.totalBytes || 0, sent: x.bytesSent || 0, bps: x.bytesPerSec || 0, state: x.state, error: x.error || null });
    const completed = F.list.filter(r => !activeState(r.state));
    if (completed.length > 20) {
      const old = completed.pop();
      F.byId.delete(old.id);
      F.list.splice(F.list.indexOf(old), 1);
    }
    if (quiet) return; // list_session_transfers 동기화: 카드를 저절로 열지 않음
    if (!prevState && rec.dir === 'send') showCard(false);
    if (prevState === rec.state && activeState(rec.state)) { tickRow(rec); renderFlistBtn(); }
    else renderCard();
    scheduleHide();
  }
  /* §11.4 list_session_transfers — 진행 중 + 최근 20건 (창을 늦게 열었거나 새로 고쳐도 목록 복원) */
  async function syncTransfers() {
    try {
      const list = await ipc.listSessionTransfers(sessionId);
      if (Array.isArray(list)) list.slice().reverse().forEach((x) => { if (!F.byId.has(x.transferId)) upsertFile(x, true); });
    } catch (e) { /* 구버전 백엔드: 이벤트로만 */ }
    if (!fcard.hidden) renderCard(); else renderFlistBtn();
  }
  const activeCount = () => F.list.filter((r) => activeState(r.state)).length;
  function renderFlistBtn() {
    const b = $('#b-flist'), n = activeCount(), badge = $('#flist-n');
    badge.hidden = !n;
    badge.textContent = n > 99 ? '99+' : String(n);
    b.setAttribute('aria-expanded', String(!fcard.hidden));
    const label = n ? t('전송 목록, 진행 중 {n}건', { n }) : t('전송 목록');
    b.setAttribute('aria-label', label);
    b.dataset.tip = (fcard.hidden ? t('파일 목록') : t('파일 목록 닫기')) + (n ? ' · ' + t('진행 중 {n}건', { n }) : '');
  }
  const pctOf = (r) => (r.total ? Math.min(100, Math.floor((r.sent / r.total) * 100)) : r.state === 'done' ? 100 : 0);
  function metaOf(r) {
    if (activeState(r.state)) return `${pctOf(r)}% · ${r.bps ? fmtSize(r.bps) + '/s' : r.state === 'hashing' ? t('확인 중') : r.state === 'queued' ? t('대기') : '…'}`;
    if (r.state === 'done') return fmtSize(r.total) + ' · ' + (r.dir === 'receive' ? t('받음') : t('보냄'));
    if (r.state === 'failed') return t('실패') + (r.error ? ' · ' + ipc.errText(r.error) : '');
    return t('취소됨');
  }
  function tickRow(r) {
    const row = fcard.querySelector(`[data-tid="${CSS.escape(r.id)}"]`); if (!row) return;
    row.querySelector('.fr-meta').textContent = metaOf(r);
    const pb = row.querySelector('.fbar'); if (pb) { pb.value = pctOf(r); pb.setAttribute('aria-label', `${TD.safeDisplay(r.name)} ${pctOf(r)}%`); }
  }
  function rowEl(r) {
    const btns = [];
    if (activeState(r.state)) btns.push(TD.ib('close', t('{file} 전송 취소', { file: r.name }), () => ipc.cancelFileTransfer(r.id).catch((e) => TD.toast(ipc.errText(e), 'err')), { sm: true, tip: t('취소') }));
    else if (r.state === 'done') {
      btns.push(TD.ib('folder', r.dir === 'receive' ? t('저장 폴더 열기') : t('파일 위치 열기'), () => ipc.openTransferFolder(r.id).catch((e) => TD.toast(t('폴더를 열 수 없습니다') + ' · ' + ipc.errText(e), 'err')), { sm: true }));
      btns.push(TD.ib('copy', t('경로 복사'), () => ipc.copyTransferPath(r.id).then(() => TD.toast(t('경로를 복사했습니다'), 'ok', { key: 'copy-path' })).catch((e) => TD.toast(ipc.errText(e), 'err')), { sm: true }));
    } else if (r.state === 'failed' && r.dir === 'send') {
      // Drop authorization is single-use. A retry starts a new selection and keeps the failed row.
      btns.push(TD.ib('retry', t('{file} 다시 보내기', { file: r.name }), pickFiles, { sm: true, tip: t('다시 보내기') }));
    }
    if (!activeState(r.state)) btns.push(TD.ib('close', t('목록에서 지우기'), () => forget(r.id), { sm: true }));
    return h('li', { class: 'frow ' + r.state, data: { tid: r.id } }, [
      TD.icon(r.dir === 'receive' ? 'download' : 'upload', true),
      h('span', { class: 'fr-tx' }, [
        h('span', { class: 'fr-top' }, [
          h('span', { class: 'fr-dir', text: r.dir === 'receive' ? t('받기') : t('보내기') }),
          h('span', { class: 'fr-name ell', text: r.name, attrs: { 'data-tip': r.name + ' · ' + fmtSize(r.total), 'data-tip-one': '' } }),
        ]),
        h('span', { class: 'fr-meta ell', text: metaOf(r) })]),
      h('span', { class: 'fr-acts' }, btns),
      activeState(r.state) ? h('progress', { class: 'fbar', attrs: { max: '100', value: String(pctOf(r)), 'aria-label': `${r.name} ${pctOf(r)}%` } }) : null,
    ]);
  }
  function renderCard() {
    renderFlistBtn();
    if (fcard.hidden) return;
    const focused = fcard.contains(document.activeElement) ? document.activeElement : null;
    const tid = focused?.closest('[data-tid]')?.dataset.tid;
    const idx = tid ? Array.from(focused.parentElement.children).indexOf(focused) : -1;
    const scrollTop = $('.bd-hist-list', fcard)?.scrollTop;
    const close = TD.ib('close', t('파일 전송 카드 닫기'), () => hideCard(true), { id: 'bd-hide', sm: true, tip: t('닫기 · Esc') });
    if (!F.list.length) {
      fcard.replaceChildren(h('div', { class: 'bd-empty-bar' }, [TD.icon('file-send', true),
        h('div', { class: 'grow', text: t('아직 전송한 파일이 없습니다 · 파일을 창에 끌어다 놓거나 상단 파일 보내기 버튼을 누르세요.') }), close]));
      return;
    }
    const rows = h('ul', { class: 'fc-list bd-hist-list' }, F.list.map(rowEl));
    fcard.replaceChildren(h('section', { class: 'bd-hist' }, [
      h('div', { class: 'fc-h' }, [h('strong', { class: 'grow', text: t('전송 목록') }), close]), rows,
    ]));
    if (scrollTop) rows.scrollTop = scrollTop;
    if (focused) {
      const next = tid ? fcard.querySelector('[data-tid="' + CSS.escape(tid) + '"] .fr-acts')?.children[idx] :
        document.getElementById(focused.id);
      if (next && !next.disabled) next.focus({ preventScroll: true });
    }
  }
  function showCard(manual) {
    clearTimeout(F.fadeT); clearTimeout(F.hideT);
    fcard.classList.remove('leaving');
    if (manual) F.manual = true; // 손으로 연 카드는 자동으로 숨기지 않음 (Esc · 다시 누름 · × 로만 닫힘)
    if (fcard.hidden) { fcard.hidden = false; renderCard(); }
    renderFlistBtn();
  }
  function hideCard(refocus) {
    clearTimeout(F.hideT); clearTimeout(F.fadeT);
    fcard.classList.remove('leaving');
    const wasManual = F.manual;
    fcard.hidden = true; F.manual = false;
    renderToolbar();
    if (!refocus) return;
    // 목록 버튼으로 열었으면 그 버튼으로 포커스를 돌려줌
    const b = $('#b-flist');
    if (wasManual && !b.hidden && OV.open) b.focus(); else focusCanvas();
  }
  async function toggleList() {
    if (!fcard.hidden) { hideCard(true); return; }
    showCard(true);
    await syncTransfers();
    const first = fcard.querySelector('#bd-hide, .fc-list button');
    if (OV.kb && first) first.focus();
  }
  /* 모두 끝나면 2.4초 뒤 800ms 페이드로 숨김 · 호버/포커스 중엔 멈춤 · 손으로 연 카드는 떠날 때부터 */
  function scheduleHide() {
    clearTimeout(F.hideT);
    if (fcard.hidden || F.hover || fcard.contains(document.activeElement) || F.list.some((r) => activeState(r.state)) || F.manual) return;
    F.hideT = setTimeout(() => { fcard.classList.add('leaving'); F.fadeT = setTimeout(() => hideCard(false), 800); }, 2400);
  }
  fcard.addEventListener('pointerenter', () => { F.hover = true; clearTimeout(F.hideT); clearTimeout(F.fadeT); fcard.classList.remove('leaving'); });
  fcard.addEventListener('pointerleave', () => { F.hover = false; scheduleHide(); });
  fcard.addEventListener('focusin', () => { clearTimeout(F.hideT); clearTimeout(F.fadeT); fcard.classList.remove('leaving'); });
  fcard.addEventListener('focusout', () => setTimeout(() => { if (!fcard.contains(document.activeElement)) scheduleHide(); }, 0));
  fcard.addEventListener('keydown', (e) => { if (e.key === 'Escape') { e.preventDefault(); e.stopPropagation(); hideCard(true); } });
  function forget(id) { F.byId.delete(id); F.list = F.list.filter((r) => r.id !== id); if (!F.list.length && !F.manual) hideCard(true); else renderCard(); }
  const showDrop = (on) => { drop.hidden = !on || !acceptsDrops(); drop.classList.toggle('deny', on && !canFile()); };
  // 미리보기(브라우저): DOM 드래그 — 실제 Tauri 는 tauri://drag-* (로컬 경로 제공)로 처리
  let dragDepth = 0;
  const hasFiles = (e) => !!(e.dataTransfer && Array.from(e.dataTransfer.types || []).includes('Files'));
  window.addEventListener('dragenter', (e) => { if (!hasFiles(e)) return; e.preventDefault(); dragDepth += 1; showDrop(true); });
  window.addEventListener('dragover', (e) => { if (!hasFiles(e)) return; e.preventDefault(); e.dataTransfer.dropEffect = acceptsDrops() && canFile() ? 'copy' : 'none'; });
  window.addEventListener('dragleave', (e) => { if (!hasFiles(e)) return; dragDepth = Math.max(0, dragDepth - 1); if (!dragDepth) showDrop(false); });
  window.addEventListener('drop', (e) => {
    if (!hasFiles(e)) return;
    e.preventDefault(); dragDepth = 0; showDrop(false);
    if (!acceptsDrops()) return;
    sendFiles(Array.from(e.dataTransfer.files || []).map((f) => f.path || f.name));
  });
  ipc.onDragDrop((ev) => {
    if (!acceptsDrops()) { showDrop(false); return; }
    if (ev.type === 'enter' || ev.type === 'over') showDrop(true);
    else if (ev.type === 'leave') showDrop(false);
    else if (ev.type === 'drop') { showDrop(false); sendFiles(Array.isArray(ev.paths) ? ev.paths : []); }
  }).catch(() => {});
  /* The picker and file drops share the same transfer gate. */
  let picking = false;
  async function pickFiles() {
    if (!canFile()) { TD.toast(sendBlock(), 'warn', { key: 'file-deny' }); return; }
    if (!ipc.isTauri) { $('#file-pick').click(); return; }
    if (picking) return;
    picking = true;
    const b = $('#b-file'); b.setAttribute('aria-busy', 'true');
    try {
      const list = await ipc.pickAndSendFiles(sessionId);
      if (Array.isArray(list)) list.forEach((x) => upsertFile(x));
    } catch (e) {
      if (/not found|unknown command/i.test(ipc.rawErr(e))) { drop.classList.add('hint'); showDrop(true); setTimeout(() => { drop.classList.remove('hint'); showDrop(false); }, 1400); }
      else TD.toast(t('파일 보내기 실패') + ' · ' + ipc.errText(e), 'err', { key: 'file-fail' });
    } finally { picking = false; b.removeAttribute('aria-busy'); }
  }
  $('#b-file').addEventListener('click', guardDisabled($('#b-file'), pickFiles));
  // #b-flist = 전송 목록 토글 (비어 있어도 · 보기 전용이어도 열림)
  $('#b-flist').addEventListener('click', toggleList);

  /* ---------- §11.4 자석 모드 (분리 뷰어 창 가장자리 16px 자동 붙이기 · 드래그 중 Alt 로 일시 해제) ---------- */
  function syncSnapBtn() {
    const b = $('#b-snap');
    b.setAttribute('aria-pressed', String(!!S.snap));
    b.setAttribute('aria-label', t('자석 모드'));
    b.dataset.tip = t(S.snap ? '자석 모드 켜짐' : '자석 모드 꺼짐') + ' · ' + t('붙이면 함께 이동 · Alt로 분리');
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
  $('#file-pick').addEventListener('change', (e) => { sendFiles(Array.from(e.target.files || []).map((f) => f.name)); e.target.value = ''; });

  /* ---------- 프레임 수신 & 디코딩 (패널별) ---------- */
  function sizeCanvas(p, w, hgt) {
    if (p.canvas.width !== w || p.canvas.height !== hgt) { p.canvas.width = w; p.canvas.height = hgt; }
  }
  const currentFrame = (p, gen) => gen === S.frameGen && S.display === 'ready' && !S.ended && !S.reconnecting && panes.get(p.mid) === p;
  async function render(p, buf, gen) {
    if (!currentFrame(p, gen)) return;
    const f = TD.frame.parseFrame(buf);
    if (f.monitorId !== p.mid) return; // 다른 모니터 프레임은 절대 이 패널에 그리지 않음
    if (f.codec === TD.frame.CODEC.H264) {
      if (!p.h264) p.h264 = new TD.frame.H264Sink((frame) => {
        if (!currentFrame(p, gen)) return;
        sizeCanvas(p, frame.displayWidth, frame.displayHeight);
        p.ctx.drawImage(frame, 0, 0, p.canvas.width, p.canvas.height);
        markFrame(p);
      }, () => requestKey());
      p.h264.feed(f);
      return;
    }
    if (!p.gotFrame && !f.isKeyframe) { requestKey(); return; }
    const rects = await TD.frame.decodeRects(f);
    if (!currentFrame(p, gen)) return;
    if (f.isKeyframe) sizeCanvas(p, f.width, f.height);
    else if (p.canvas.width !== f.width || p.canvas.height !== f.height) { requestKey(); return; }
    for (const r of rects) p.ctx.putImageData(new ImageData(r.rgba, r.width, r.height), r.x, r.y);
    markFrame(p);
  }
  function markFrame(p) {
    const firstFrame = !p.gotFrame;
    if (firstFrame) { p.gotFrame = true; p.el.classList.remove('waiting'); }
    if (!S.gotFrame) { S.gotFrame = true; quick.sync(); stage.classList.remove('waiting'); if (!S.reconnecting && !S.ended && S.display === 'ready') card(null); }
    if (firstFrame) { renderMoveButton(); quick.sync(); }
    if (S.info?.activeDesktop === 'winlogon' && !$('#c-fps').classList.contains('uac') && canInput()) renderChip();
    const now = performance.now();
    S.ft[S.fti] = now; S.fti = (S.fti + 1) % FT_N;
    S.lastFrameAt = now;
    stats.framesDrawn += 1;
  }
  function requestKey(force) { const now = performance.now(); if (force || now - S.keyAsked > 1000) { S.keyAsked = now; ipc.sendSessionControl(sessionId, { kind: 'requestKeyframe' }).catch(() => {}); } }

  const toArrayBuffer = (buf) => (buf instanceof ArrayBuffer ? buf
    : buf && buf.buffer instanceof ArrayBuffer ? buf.buffer.slice(buf.byteOffset, buf.byteOffset + buf.byteLength)
      : Array.isArray(buf) ? new Uint8Array(buf).buffer : null);

  /** 패널 하나의 프레임 1회 당기기. 이미 진행 중이면 pending 표시 → 끝나는 즉시 재실행(await 중첩 없음). */
  async function pullFrame(p) {
    if (S.ended || S.reconnecting || !p || panes.get(p.mid) !== p) return;
    if (p.pulling) { p.pendingPull = true; return; }
    p.pulling = true;
    try {
      do {
        p.pendingPull = false;
        const gen = S.frameGen;
        const ab = toArrayBuffer(await ipc.pollViewerFrame(sessionId, p.mid));
        if (ab && ab.byteLength) await render(p, ab, gen);
        p.failures = 0;
      } while (p.pendingPull && !S.ended && !S.reconnecting && panes.get(p.mid) === p);
    } catch (e) {
      if (panes.get(p.mid) !== p || detaching || !targetIds().includes(p.mid)) return;
      p.failures += 1;
      if (p.failures % 10 === 1) console.warn('frame', TD.i18n.code(ipc.rawErr(e)) || 'error');
      requestKey();
      if (p.failures > 30 && !S.reconnecting) ended(() => ({ title: t('화면을 받을 수 없습니다'), sub: ipc.errText(e), actions: [againBtn, closeBtn] }));
    } finally { p.pulling = false; }
  }
  function rafLoop() {
    if (S.ended) return;
    for (const p of panes.values()) if (!p.pulling) { stats.rafPulls += 1; pullFrame(p); }
    requestAnimationFrame(rafLoop);
  }
  setInterval(renderChip, 500);

  /* ---------- 입력 (패널별 좌표 → 그 패널의 monitorId) ---------- */
  // Preserve FIFO across resets. Only explicit key cleanup can cross a generation boundary.
  let inputTail = Promise.resolve();
  function queueInput(invoke, cleanup = false) {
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
    clearTimeout(S.move.timer);
    S.move.timer = null;
    S.move.queued = null;
    K.held = []; K.swallow.clear();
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
    const sc = Math.min(r.width / p.canvas.width, r.height / p.canvas.height);
    const w = p.canvas.width * sc, hh = p.canvas.height * sc;
    return { left: r.left + (r.width - w) / 2, top: r.top + (r.height - hh) / 2, width: w, height: hh };
  }
  function norm(e, p) {
    const r = contentRect(p);
    const x = (e.clientX - r.left) / r.width, y = (e.clientY - r.top) / r.height;
    return { x: Math.min(1, Math.max(0, x)), y: Math.min(1, Math.max(0, y)), inside: x >= 0 && x <= 1 && y >= 0 && y <= 1, mid: p.mid };
  }
  function sendMove(n, follow, press) {
    S.move.last = performance.now();
    S.move.queued = null;
    stats.movesSent += 1;
    stats.lastMove = { monitorId: n.mid, normX: n.x, normY: n.y };
    const generation = S.inputGen, pane = panes.get(n.mid);
    const current = () => generation === S.inputGen && canInput() && pane?.gotFrame && panes.get(n.mid) === pane;
    return queueInput(async () => {
      if (!current()) return;
      const moved = await ipc.sendSessionInput(sessionId, { kind: 'mouseMove', monitorId: n.mid, normX: n.x, normY: n.y });
      // A panel can disappear while the IPC call is pending. Never press or
      // scroll at the previous cursor location when the target was rejected.
      if (!moved || !follow || !current()) return;
      const sent = await ipc.sendSessionInput(sessionId, follow);
      if (press) press.sent = !!sent;
    }).catch(e => {
      if (!S.ended) console.warn('input', TD.i18n.code(ipc.rawErr(e)) || 'error');
      if (press && generation === S.inputGen) releaseAll();
    });
  }
  const BTN = ['left', 'middle', 'right', 'x1', 'x2'];
  function bindPane(p) {
    const cv = p.canvas;
    cv.addEventListener('pointermove', (e) => {
      if (!canInput() || paneDrag || !acceptsDrops() || (e.buttons && !S.buttons.size)) return;
      const n = norm(e, p);
      if (n.inside) picker.point(p.mid, e);
      if ((!n.inside || !p.gotFrame) && !S.buttons.size) return;
      const since = performance.now() - S.move.last;
      if (since >= MOVE_INTERVAL_MS) { clearTimeout(S.move.timer); S.move.timer = null; sendMove(n); return; }
      S.move.queued = n;
      if (!S.move.timer) S.move.timer = setTimeout(() => { S.move.timer = null; if (S.move.queued && canInput()) sendMove(S.move.queued); }, Math.ceil(MOVE_INTERVAL_MS - since));
    });
    cv.addEventListener('pointerdown', (e) => {
      if (paneDrag || !acceptsDrops()) return;
      if (S.pop) { e.preventDefault(); setPop(null); focusCanvas(); return; }
      if (pendingWinIds || detaching) return;
      // 원격 화면 클릭 = 툴바 · 팝오버 0ms 즉시 수축 (상단에서 클릭했다면 영역을 벗어날 때까지 재개방 안 함)
      if (!TD.dialogOpen()) {
        if (!toolbarTools.pinned()) ovSnapClose();
        OV.inside = toolbarTools.nearTop() && e.clientY < 48; OV.block = OV.inside;
      }
      setActive(p.mid);
      focusCanvas();
      const n = norm(e, p);
      if (!n.inside || !p.gotFrame) return;
      picker.point(p.mid, e);
      flushHeld();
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
      const press = S.buttons.get(b);
      if (!press || press.pointerId !== e.pointerId) return;
      if (S.move.queued) { clearTimeout(S.move.timer); S.move.timer = null; sendMove(S.move.queued); }
      S.buttons.delete(b);
      queueInput(() => press.sent && ipc.sendSessionInput(sessionId, { kind: 'mouseButton', button: b, pressed: false }))
        .catch(() => releaseAll());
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
        flushHeld();
        clearTimeout(S.move.timer); S.move.timer = null;
        sendMove(n, { kind: 'mouseWheel', deltaX: dx, deltaY: dy });
      }
    }, { passive: false });
  }

  // Only defer potential local shortcut prefixes. Send physical Shift even during IME composition.
  const HOLDABLE = new Set(['ControlLeft', 'ControlRight', 'AltLeft']);
  const isShift = (code) => code === 'ShiftLeft' || code === 'ShiftRight';
  const K = { held: [], swallow: new Set() };
  const modifiers = new Set(['Shift', 'Control', 'Alt', 'Meta']);
  function resolveCode(e) {
    if (TD.scancodes.fromCode(e.code)) return e.code;
    if (modifiers.has(e.key)) return e.key + (e.location === 2 ? 'Right' : 'Left');
    return e.code;
  }
  function sendKey(code, pressed) {
    const k = TD.scancodes.fromCode(code);
    if (k) send({ kind: 'key', scancode: k.scancode, extended: k.extended, pressed, virtualKey: k.virtualKey });
  }
  function flushHeld() {
    const held = K.held; K.held = [];
    if (!canInput() || !activePane()?.gotFrame) return;
    for (const code of held) { S.pressed.add(code); sendKey(code, true); }
  }
  function dropHeld() { for (const code of K.held) K.swallow.add(code); K.held = []; }
  function localAction(e, c) {
    if (e.metaKey || e.isComposing || (e.getModifierState && e.getModifierState('AltGraph'))) return null;
    if (e.ctrlKey && e.altKey && !e.shiftKey) {
      if (c === 'Space') return quick.openPalette;
      if (c === 'KeyQ') return quick.toggle;
      if (c === 'Home') return () => toggleToolbar(true);
      if (c === 'KeyM') return () => cycleMonitor();
    }
    if (e.ctrlKey && e.altKey && e.shiftKey) {
      const d = /^Digit([1-4])$/.exec(c);
      if (d) { const m = mons()[Number(d[1]) - 1]; return () => { if (m) monitorKey(m.id); }; }
    }
    return quick.shortcut(e);
  }
  const typingTarget = (el) => el && (el.tagName === 'INPUT' || el.tagName === 'TEXTAREA' || el.isContentEditable);
  const isCanvas = (el) => !!(el && el.classList && el.classList.contains('rc'));
  window.addEventListener('keydown', (e) => {
    if (e.defaultPrevented) { K.swallow.add(resolveCode(e)); return; }
    if (paneDrag || drag || toolbarTools.dragging() || picker.active() || TD.monitorMenu.active()) return;
    if (document.activeElement?.classList.contains('split-sash') && !(e.ctrlKey && e.altKey && e.code === 'Home')) return;
    if (TD.dialogOpen() || (typingTarget(document.activeElement) && !document.activeElement.matches('.cbox'))) return;
    const code = resolveCode(e);
    if (e.repeat && (K.swallow.has(code) || K.held.includes(code))) { e.preventDefault(); return; }
    const act = localAction(e, code);
    if (act) {
      e.preventDefault();
      dropHeld();
      K.swallow.add(code);
      if (e.repeat) return;
      stats.localShortcuts += 1;
      act();
      return;
    }
    const ae = document.activeElement;
    if (S.pop || (ae && !isCanvas(ae) && ae !== document.body)) return;
    if (!canInput() || !activePane()?.gotFrame) return;
    e.preventDefault();
    const plainAltRight = code === 'AltRight' && e.key === 'Alt' && !e.isComposing && !e.getModifierState?.('AltGraph');
    const localShift = isShift(code) && !e.isComposing && !e.getModifierState?.('AltGraph') &&
      K.held.some(k => HOLDABLE.has(k) || k === 'AltRight');
    if ((HOLDABLE.has(code) || plainAltRight || localShift) && Array.from(S.pressed).every(isShift) && !K.held.includes(code)) {
      K.held.push(code);
      return;
    }
    const k = TD.scancodes.fromCode(code);
    if (!isShift(code)) flushHeld();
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
    if (e.key === 'Shift' && !S.pressed.has(code)) {
      // Release the sole tracked side if the keyup lost its location.
      if (S.pressed.has('ShiftRight') || K.held.includes('ShiftRight')) code = 'ShiftRight';
      else if (S.pressed.has('ShiftLeft') || K.held.includes('ShiftLeft')) code = 'ShiftLeft';
    }
    if (K.swallow.delete(code) && !S.pressed.has(code)) { e.preventDefault(); return; }
    if (K.held.includes(code)) flushHeld();
    if (!S.pressed.delete(code)) return;
    e.preventDefault();
    sendKey(code, false);
  });
  // 키 고착 방지: 포커스 상실 · 숨김 · 창 닫힘 시 즉시 ReleaseAllKeys
  window.addEventListener('blur', releaseAll);
  document.addEventListener('visibilitychange', () => { if (document.hidden) releaseAll(); });
  window.addEventListener('pagehide', () => {
    releaseAll();
    if (!ipc.isTauri && TD.mock) TD.mock.unregisterWindow(sessionId);
  });

  /* ---------- 설정 · 언어 (전 창 동기화) ---------- */
  function adoptPrefs(p, fromEvent = false, revision = clipRevision, clickRead = clickRevision) {
    if (!p) return;
    ipc.applyTheme(p.theme);
    if (p.language && TD.i18n.pref !== p.language) TD.i18n.setPref(p.language);
    applyHidden(TD.toolbarHidden(p));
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
    const revision = clipRevision, clickRead = clickRevision;
    try { adoptPrefs(await ipc.getUiPreferences(), false, revision, clickRead); } catch (e) { /* 기본값 유지 */ }
  }
  function relabel() {
    quick.relabel();
    renderToolbar(); renderChip(); renderPanes(); setTitle(); drawCard();
    if (S.pop === 'help') renderHelp();
    if (S.pop === 'custom') renderCustom();
    if (!fcard.hidden) renderCard();
    renderFlistBtn(); syncSnapBtn(); renderVddBtns(); toolbarTools.refresh();
  }
  TD.i18n.onChange(relabel);

  /* ---------- 시작 ---------- */
  async function pingLoop() {
    if (S.ended || !S.info) return;
    try { const p = await ipc.pingPeer(S.info.peerIp); S.path = p.connectionKind; S.latency = p.latencyMs; } catch (e) { S.path = 'unknown'; }
    renderChip();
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
    toolbarTools.connect(info.peerId);
    quick.connect(info.peerId).catch(() => TD.toast(t('빠른 액션을 불러오지 못했습니다'), 'err'));
    drawCard();
    setDisplay(info.displayState || (mons().length ? 'ready' : 'waitingDisplay'), { uipi: !!info.uipiBlocked, epoch: info.epoch, controllable: info.controllable });
    setTitle();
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
      if (connected && next.displayState) setDisplay(next.displayState, { uipi: typeof next.uipiBlocked === 'boolean' ? next.uipiBlocked : undefined, epoch: Number.isFinite(next.epoch) ? next.epoch : undefined });
      applyMode(); renderPanes(); renderToolbar(); renderChip(); setTitle();
      if (!S.ended) onSessionState(next);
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
    await ipc.listen(ipc.EVENTS.fileProgress, upsertFile);
    await ipc.listen(ipc.EVENTS.fileTransferUpdated, upsertFile);
    await ipc.listen(ipc.EVENTS.serviceAlert, (a) => { if (a && a.message) TD.toast(ipc.errText(a.message), a.level === 'error' ? 'err' : 'warn'); });
    pingLoop(); setInterval(pingLoop, 5000);
    syncTransfers();
    // The initial read and event registration are not atomic.
    await refreshWindowSet();
    if (S.ended) return;
    if (!refreshing && !refreshPending && !pendingWinIds && !detaching) rememberLayout();
    // 첫 표시: 툴바를 잠깐 보여 준 뒤 접음(수축 측정에서 제외)
    setOv(true);
    OV.peek = setTimeout(() => {
      if (!toolbarTools.pinned() && !toolbarTools.dragging() && (S.clickOnly || (!OV.inside && !ovHeld()))) setOv(false);
    }, FIRST_PEEK_MS);
    focusCanvas();
    for (const p of panes.values()) pullFrame(p);
    requestAnimationFrame(rafLoop);
  }
  /* QA 진단용 읽기 전용 상태 */
  TD.viewerState = () => ({ winIds: S.winIds.slice(), activeMid: S.activeMid, openIds: S.openIds.slice(), reconnecting: S.reconnecting, ended: S.ended, hidden: S.hidden.slice(), clipSync: S.clipSync, clickOnly: S.clickOnly, files: F.list.length, fps: fpsNow(), display: S.display, uipi: S.uipi, snap: S.snap, canInput: !!canInput(), title: S.info ? peerTitle() : '', monitors: mons().map((m) => m.id), manual: F.manual });
  start();
})();

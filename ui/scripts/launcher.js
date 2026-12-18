/* 메인 런처 v0.4.0 — 40px 프레임리스 타이틀바 + 44px 행 목록 + 글래스 시트.
 * 첫 페인트는 정적 HTML(머리행 · 스켈레톤 6행) → 이벤트 구독 완료 → load() → body.is-loading 해제.
 * 연결 대기: 행 배경 --sel-bg + 14px 링 + 실제 단계 문구(tailnet://connect-stage: 연결 중 → 호스트 지문 확인 중 → 인증 중
 *            → 승인 대기 · 0:27 / PIN 확인 중 → 화면 여는 중) + 승인 축소 막대 + [취소](Esc = cancel_connect).
 * v0.4: #filters 제거(검색 중심) · PC 별칭(peerAliases: 목록 · 검색 · 팔레트 · 대화상자 · 토스트 · 뷰어 제목) ·
 *       승인 재동기화(get_pending_approvals · 창 복귀) · respond_approval=false 는 만료 안내 · host-state-changed 즉시 반영 ·
 *       지문 불일치는 [td:tofu.mismatch] 만 · 창을 하나도 못 열면 live 로 표시하지 않고 세션을 정리.
 * v1.1: 수신 세션(SessionInfoDto.isHost) = "내 PC에 연결 중" 라이브 띠(#host-live: 화면 가리기 · 연결 끊기) + 상태 열 배지.
 *       PC 숨기기(hiddenPeerIds): 행 우클릭 [목록에서 숨기기] · [오프라인 PC 일괄 숨기기](팔레트에도) + [실행 취소] 토스트 ·
 *       목록 아래 조용한 #hidden-bar(숨긴 PC 가 없으면 숨김 → 화면 변화 0) · 펼치면 흐린 행 + [다시 표시]. */
(function () {
  'use strict';
  const TD = window.TD;
  const { $, h } = TD;
  const t = TD.t;
  const ipc = TD.ipc;
  const PRESETS = [
    { value: 'primary', label: '기본', tip: '주 모니터 1개를 창 하나로' },
    { value: 'split', label: '스플릿', tip: '모니터 최대 4개를 창 하나에 나란히' },
    { value: 'allWindows', label: '모니터별 창', tip: '모니터를 최대 4대까지 각각 새 창으로 엽니다' },
    { value: 'last', label: '마지막', tip: '이 PC에서 마지막으로 쓴 배치' },
  ];
  const LAST_LAYOUT_KEY = TD.layout.LAST_KEY;
  const RECONNECT_KEY = 'td.reconnect';
  const MAX_VIEWER_PCS = 4; // 다중 PC 동시 발신 최대 4대
  const APPROVAL_MS = 30000;
  const S = { app: null, peers: [], q: '', rows: new Map(), approvals: [], approvalOpen: null, approvalReq: null, answered: new Set(), notice: null, tofuOpen: null, loaded: false, hiddenOpen: false };
  const liveRows = () => Array.from(S.rows.values()).filter((r) => r.phase === 'live');
  const row = (id) => { if (!S.rows.has(id)) S.rows.set(id, { phase: 'idle' }); return S.rows.get(id); };
  const prefs = () => (S.app && S.app.uiPreferences) || {};
  /* §11.4 별칭: 있으면 굵은 제목 · 대화상자 · 토스트 · 팔레트 · 뷰어 제목 모두 별칭 우선 */
  const aliasOf = (peerId) => { const a = (prefs().peerAliases || {})[peerId]; return typeof a === 'string' && a.trim() ? a.trim() : null; };
  const nameOf = (p) => TD.safeDisplay(p ? aliasOf(p.peerId) || p.hostName : '');
  const nameById = (peerId, fallback) => { const p = S.peers.find((x) => x.peerId === peerId); return TD.safeDisplay(aliasOf(peerId) || (p ? p.hostName : fallback || '')); };
  /* 숨긴 PC (preferences.hiddenPeerIds). 연결 중 · 연결됨(발신)이거나 내 PC 에 들어와 있는(수신) PC 는
   * 숨김 목록에 있어도 본 목록에 그대로 보입니다 — 진행 중인 연결을 끊을 길이 사라지지 않게. */
  const hiddenIds = () => { const list = prefs().hiddenPeerIds; return Array.isArray(list) ? list : []; };
  const peerBusy = (p) => { const r = S.rows.get(p.peerId); return !!(r && (r.phase === 'connecting' || r.phase === 'live')) || !!hostFor(p); };
  const isHidden = (p, ids) => (ids || hiddenIds()).includes(p.peerId) && !peerBusy(p);
  const offlineVisible = () => { const ids = hiddenIds(); return S.peers.filter((p) => !p.online && !ids.includes(p.peerId) && !peerBusy(p)); };

  /* ---------- 셀 ---------- */
  function pathEl(p) {
    if (!p.online) return h('span', { class: 'path', attrs: { 'data-tip': t('테일넷에서 오프라인') } }, [h('span', { class: 'dot', attrs: { 'aria-hidden': 'true' } }), t('오프라인')]);
    const kind = p.connectionKind === 'direct' ? 'Direct' : p.connectionKind === 'derp' ? 'DERP' : t('확인 중');
    const ms = p.latencyMs != null ? ' ' + p.latencyMs + 'ms' : '';
    const hi = p.latencyMs != null && p.latencyMs >= 300;
    const tone = hi ? 'err' : p.connectionKind === 'direct' ? 'ok' : p.connectionKind === 'derp' ? 'vio' : '';
    const tip = hi ? t('지연이 큽니다 · 자동 화질이 낮아집니다') : p.connectionKind === 'direct' ? t('P2P 직접 경로') : p.connectionKind === 'derp' ? t('Tailscale DERP 중계 경로') : t('경로 확인 중');
    return h('span', { class: 'path' + (hi ? ' hi' : ''), attrs: { 'data-tip': tip } }, [h('span', { class: 'dot ' + tone, attrs: { 'aria-hidden': 'true' } }), h('span', { class: 'ell', text: kind + ms })]);
  }
  const mmss = (ms) => { const s = Math.max(0, Math.ceil(ms / 1000)); return Math.floor(s / 60) + ':' + String(s % 60).padStart(2, '0'); };
  /* §11.2 tailnet://connect-stage → 행 단계 (이벤트가 없는 구버전 백엔드는 "연결 중" 그대로 — 가짜 타이머 없음) */
  const STAGES = { dialing: 'dial', fingerprint: 'fp', handshaking: 'auth', approvalSent: 'approval', pinVerifying: 'pin', rememberVerifying: 'auth', opening: 'open' };
  function stageText(r) {
    if (r.stage === 'approval') return t('승인 대기 · {time}', { time: mmss(r.deadline - Date.now()) });
    if (r.stage === 'fp') return t('호스트 지문 확인 중');
    if (r.stage === 'auth') return t('인증 중');
    if (r.stage === 'pin') return t('PIN 확인 중');
    if (r.stage === 'open') return t('화면 여는 중');
    return t('연결 중');
  }
  function onStage(ev) {
    if (!ev || !ev.peerId || !STAGES[ev.stage]) return;
    const r = S.rows.get(ev.peerId);
    if (!r || r.phase !== 'connecting') return;
    const st = STAGES[ev.stage];
    if (st === 'approval') {
      const secs = Number.isFinite(ev.timeoutSecs) && ev.timeoutSecs > 0 ? ev.timeoutSecs : APPROVAL_MS / 1000;
      r.total = secs * 1000; r.deadline = Date.now() + r.total;
    }
    r.stage = st;
    syncBusyTimer();
    tickBusy();
  }
  /* 이 PC 로 들어온 수신 세션(최대 1개) — 끊긴 세션은 없는 것으로 봄 */
  const hostSession = () => { const hs = S.app && S.app.hostSession; return hs && hs.state !== 'disconnected' ? hs : null; };
  const hostFor = (p) => { const hs = hostSession(); return hs && hs.peerId === p.peerId ? hs : null; };
  /* 수신 세션의 한 줄 상태: [톤, 아이콘, 배지 글자, 풀이] — 재연결 > 가림 > 보기 전용 > 제어 */
  function hostStatus(hs) {
    if (hs.state === 'reconnecting') return ['warn', 'sync', t('재연결 대기'), t('연결이 잠시 끊겨 이 PC가 다시 연결되기를 기다리고 있습니다')];
    if (hs.privacyPaused) return ['warn', 'eye-off', t('화면 가림 중'), t('이 PC에 내 화면을 보여 주지 않고 입력도 받지 않습니다')];
    if (hs.viewOnly) return ['vio', 'eye', t('내 PC 보는 중'), t('이 PC가 내 PC 화면을 보고 있습니다 (보기 전용)')];
    return ['ok', 'desktop', t('내 PC 제어 중'), t('이 PC가 내 PC를 원격 제어하고 있습니다')];
  }
  function stateEl(p, r) {
    const st = (cls, iconName, text, tip) => h('span', { class: 'state ' + cls, attrs: tip ? { 'data-tip': tip } : null }, [iconName ? TD.icon(iconName, true) : null, h('span', { class: 'ell st-t', text })]);
    if (r.phase === 'connecting') {
      return h('span', { class: 'state busy', attrs: { role: 'status' } }, [h('span', { class: 'ring', attrs: { 'aria-hidden': 'true' } }), h('span', { class: 'ell st-t', text: stageText(r) })]);
    }
    const hs = hostFor(p);
    const incoming = hs ? hostStatus(hs) : null;
    // 같은 PC 와 발신 · 수신이 함께 있으면 발신 상태를 보이고 풀이에 수신 상태를 덧붙임
    const both = (tip) => (incoming ? tip + '\n' + incoming[2] + ' · ' + incoming[3] : tip);
    if (r.phase === 'live') {
      const n = (r.openIds || []).length;
      return st('live', n > 1 ? 'window' : 'check', n > 1 ? t('모니터 {n}개', { n }) : t('연결됨'), both(n > 1 ? t('모니터 {n}개를 보는 중', { n }) : t('뷰어 창에서 원격 제어 중')));
    }
    if (r.phase === 'failed') return st('fail', 'warn', t('실패'), both(r.error || t('연결 실패')));
    if (incoming) return st('host t-' + incoming[0], incoming[1], incoming[2], incoming[3]);
    if (!p.online) return st('', null, '');
    if (p.screenLocked) return st('lock', 'lock', t('잠금'), t('잠금 · 로그인 화면') + (p.unattendedReady ? ' · ' + t('무인 PIN 연결 가능') : ''));
    const remembered = savedFor(p);
    if (needsAuthentication(remembered)) return st('key', 'key', t('다시 인증'), t(TD.i18n.CODES['auth.rememberExpired']));
    if (remembered) return st('key', 'key', t('기억됨'), TD.deviceScope(remembered.viewOnly) + ' · ' + TD.deviceTime(remembered.expiresAtUnix));
    if (p.unattendedReady) return st('key', 'key', t('무인'), t('무인 PIN으로 바로 연결 가능'));
    return st('', null, '');
  }
  function rowActions(p, r) {
    if (r.phase === 'live') return [
      { icon: 'window', label: '뷰어 창 열기', aria: '{name} 뷰어 창 열기', run: () => openViewer(r.sessionId), cls: 'accent' },
      { icon: 'disconnect', label: '연결 끊기', aria: '{name} 연결 끊기', run: () => disconnect(p), cls: 'danger' },
    ];
    if (r.phase === 'connecting') return [];
    return [
      r.phase === 'failed' && p.online
        ? { icon: 'retry', label: '다시 연결', aria: '{name} 다시 연결', run: () => begin(p, r.viewOnly) }
        : { icon: 'connect', label: '원격 연결', aria: '{name} 원격 연결', run: () => begin(p, false), tip: '원격 연결 · 더블클릭', disabled: !p.online },
      { icon: 'eye', label: '보기 전용 연결', aria: '{name} 보기 전용 연결', run: () => begin(p, true), disabled: !p.online },
    ];
  }
  function actButtons(p, r) {
    const name = nameOf(p);
    if (r.phase === 'connecting') return [h('button', { class: 'btn ghost sm', type: 'button', text: t('취소'), data: { fk: p.peerId + ':cancel' }, attrs: { 'aria-label': t('{name} 연결 취소', { name }), 'data-tip': t('연결 취소 · Esc') }, on: { click: () => cancel(p) } })];
    return rowActions(p, r).map((a) => TD.ib(a.icon, t(a.aria, { name }), a.run, {
      cls: a.cls, disabled: a.disabled, data: { fk: p.peerId + ':' + a.icon },
      tip: t(a.disabled ? '오프라인' : a.tip || a.label),
    }));
  }
  function rowPrimary(p) {
    const r = row(p.peerId);
    if (!p.online || r.phase === 'connecting') return;
    if (r.phase === 'live') openViewer(r.sessionId);
    else begin(p, r.phase === 'failed' ? !!r.viewOnly : false);
  }

  // Position the single menu via the external stylesheet, keeping the DOM free of inline styles.
  function findRule(selector) {
    try {
      const link = $('link[href$="styles/launcher.css"]');
      const rules = link && link.sheet && link.sheet.cssRules;
      return rules ? Array.from(rules).find((r) => r.selectorText === selector) || null : null;
    } catch { return null; }
  }
  let menuRule = findRule('#row-ctx');
  let rowMenu = null;
  function closeRowMenu(restore = true) {
    if (!rowMenu) return;
    const { menu, origin, li } = rowMenu;
    rowMenu = null;
    li.removeAttribute('aria-expanded');
    menu.remove();
    if (restore && origin.isConnected) origin.focus({ preventScroll: true });
  }
  function openRowMenu(e, p) {
    e.preventDefault();
    if (TD.dialogOpen()) return;
    closeRowMenu(false);
    TD.tooltip.hide();
    const li = e.currentTarget;
    const origin = li.contains(document.activeElement) ? document.activeElement : li;
    const menu = h('div', { id: 'row-ctx', attrs: { role: 'menu', 'aria-label': nameOf(p) } });
    const separator = () => menu.append(h('div', { attrs: { role: 'separator' } }));
    const item = ({ icon, label, vars, run, cls }) => {
      menu.append(h('button', { type: 'button', class: cls, attrs: { role: 'menuitem', tabindex: '-1' },
        on: { click: async () => {
          closeRowMenu();
          try { await run(); } catch (err) { TD.toast(ipc.errText(err), 'err'); }
        } },
      }, [TD.icon(icon, true), t(label, vars)]));
    };
    const actions = rowActions(p, row(p.peerId)).filter((a) => !a.disabled);
    actions.forEach(item);
    if (actions.length) separator();
    const alias = aliasOf(p.peerId);
    item({ icon: 'edit', label: alias ? '별칭 바꾸기…' : '별칭 설정…', run: () => aliasSheet(p) });
    if (alias) item({ icon: 'retry', label: '원래 이름 복원', run: () => saveAlias(p, null) });
    separator();
    item({ icon: 'copy', label: 'IP 복사', run: async () => {
      try { await navigator.clipboard.writeText(p.tailscaleIp); TD.toast(t('IP를 복사했습니다'), 'ok'); }
      catch { TD.toast(t('클립보드에 쓸 수 없습니다'), 'err'); }
    } });
    // 숨기기: 숨김 목록에 있는 PC 는 [목록에 다시 표시], 그 외에는 연결 중이 아닐 때만 [목록에서 숨기기]
    const listed = hiddenIds().includes(p.peerId);
    if (listed || !peerBusy(p)) {
      separator();
      if (listed) item({ icon: 'eye', label: '목록에 다시 표시', run: () => showPeer(p) });
      else item({ icon: 'eye-off', label: '목록에서 숨기기', run: () => hidePeer(p) });
    }
    const offline = offlineVisible().length;
    if (offline) {
      separator();
      item({ icon: 'eye-off', label: '오프라인 PC 일괄 숨기기 ({n}대)', vars: { n: offline }, run: hideOffline });
    }
    const items = TD.$$('button', menu);
    menu.addEventListener('keydown', (key) => {
      const i = items.indexOf(document.activeElement);
      const last = items.length - 1;
      const next = { ArrowDown: (i + 1) % items.length, ArrowUp: (i + last) % items.length, Home: 0, End: last };
      if (key.key === 'Tab') { closeRowMenu(); return; }
      if (key.key === 'Escape') closeRowMenu();
      else if (Object.hasOwn(next, key.key)) items[next[key.key]].focus();
      else return; // Native buttons handle Enter and Space.
      key.preventDefault();
      key.stopPropagation();
    });
    rowMenu = { menu, origin, li };
    li.setAttribute('aria-expanded', 'true');
    document.body.append(menu);
    const anchor = origin.getBoundingClientRect();
    const keyboard = e.type === 'keydown';
    const x = keyboard ? anchor.left + 16 : e.clientX;
    const y = keyboard ? anchor.bottom : e.clientY;
    menuRule ||= findRule('#row-ctx');
    const left = Math.max(6, Math.min(x, innerWidth - menu.offsetWidth - 6)) + 'px';
    const top = Math.max(6, Math.min(y, innerHeight - menu.offsetHeight - 6)) + 'px';
    if (menuRule) { menuRule.style.left = left; menuRule.style.top = top; }
    else { menu.style.left = left; menu.style.top = top; }
    items[0].focus({ preventScroll: true });
  }
  document.addEventListener('pointerdown', (e) => { if (rowMenu && !rowMenu.menu.contains(e.target)) closeRowMenu(); }, true);
  document.addEventListener('focusin', (e) => { if (rowMenu && !rowMenu.menu.contains(e.target)) closeRowMenu(false); });
  window.addEventListener('scroll', (e) => { if (rowMenu && e.target !== rowMenu.menu) closeRowMenu(); }, true);
  window.addEventListener('resize', () => closeRowMenu());
  window.addEventListener('blur', () => closeRowMenu());

  /* ---------- 렌더 ---------- */
  /* 검색(#q): 별칭 · 호스트명 · IP · MagicDNS · OS */
  const hay = (p) => [aliasOf(p.peerId) || '', p.hostName, p.tailscaleIp, p.dnsName, p.os].join(' ').toLowerCase();
  function filtered() {
    const q = S.q.trim().toLowerCase();
    return S.peers.filter((p) => !q || hay(p).includes(q)).sort((a, b) => (b.online - a.online));
  }
  const progVal = (r) => String(Math.round(1000 * Math.max(0, r.deadline - Date.now()) / (r.total || APPROVAL_MS)));
  const progEl = (r) => h('progress', { class: 'prog', attrs: { max: '1000', value: progVal(r), 'aria-hidden': 'true' } });
  /* 부제: MagicDNS(예: office-desktop.shrimp-home.ts.net) · IP 열이 숨는 좁은 창에서는 CSS 가 IP 로 바꿔 보여 줌 */
  function subLine(p) {
    // 별칭이 있으면 "원래호스트명 · MagicDNS"
    const dns = (p.dnsName || '').replace(/\.$/, '');
    const al = aliasOf(p.peerId);
    const pre = al ? p.hostName + ' · ' : '';
    return [
      h('small', { class: 'ell sub-dns', text: pre + (dns || p.tailscaleIp), attrs: { 'data-tip': (al ? t('원래 이름 {host}', { host: p.hostName }) + '\n' : '') + (dns ? dns + '\n' : '') + (p.os || '') } }),
      h('small', { class: 'ell sub-ip', text: pre + p.tailscaleIp }),
    ];
  }
  /* 한 행. tucked = 펼친 숨김 구역의 흐린 행: 상태 칸 없이 [다시 표시] 하나만 (우클릭 메뉴 · 더블클릭 연결은 그대로) */
  function peerRow(p, tucked) {
    const r = row(p.peerId);
    const tone = !p.online ? '' : r.phase === 'live' ? 'ok' : r.phase === 'failed' ? 'err' : p.screenLocked ? 'warn' : 'ok';
    const busy = r.phase === 'connecting';
    const title = nameOf(p);
    const label = aliasOf(p.peerId) ? title + ' (' + p.hostName + ')' : title;
    return h('li', {
      class: 'prow' + (p.online ? '' : ' off') + (r.phase === 'live' ? ' live' : '') + (busy ? ' busy' : '') + (aliasOf(p.peerId) ? ' aliased' : '') + (hostFor(p) ? ' hosting' : '') + (tucked ? ' is-hidden' : ''),
      attrs: { tabindex: '0', 'aria-haspopup': 'menu', 'aria-label': tucked ? label + ' · ' + t('숨김') : label, 'aria-busy': busy ? 'true' : null },
      data: { peer: p.peerId, fk: p.peerId + ':row' },
      on: {
        dblclick: (e) => { if (!e.target.closest('button')) rowPrimary(p); },
        contextmenu: (e) => openRowMenu(e, p),
        keydown: (e) => {
          if (e.key === 'ContextMenu' || (e.shiftKey && e.key === 'F10')) openRowMenu(e, p);
          else if (e.target === e.currentTarget && e.key === 'Enter') rowPrimary(p);
        },
      },
    }, [
      h('span', { class: 'cell-name' }, [
        h('span', { class: 'dot ' + tone, attrs: { 'aria-hidden': 'true' } }),
        h('span', { class: 'pname' }, [h('strong', { class: 'ell', text: title, attrs: title.length > 18 ? { 'data-tip': title } : null })].concat(subLine(p))),
      ]),
      h('span', { class: 'pip ell', text: p.tailscaleIp }),
      pathEl(p),
      tucked ? null : stateEl(p, r),
      h('span', { class: 'acts' }, tucked
        ? [h('button', { class: 'btn ghost sm', type: 'button', text: t('다시 표시'), data: { fk: p.peerId + ':unhide' }, attrs: { 'aria-label': t('{name} 목록에 다시 표시', { name: title }) }, on: { click: () => showPeer(p) } })]
        : actButtons(p, r)),
      busy && r.stage === 'approval' ? progEl(r) : null,
    ]);
  }
  /* 모든 PC 를 숨겨 본 목록이 비었을 때 — 빈 표 대신 되돌릴 길 두 가지 */
  function hiddenEmpty(n) {
    return h('li', { class: 'hidden-empty', id: 'hidden-empty' }, [
      TD.icon('eye-off', 'lg empty-ico'),
      h('strong', { class: 'empty-title', text: t('모든 PC를 숨겼습니다') }),
      h('span', { class: 'hidden-empty-acts' }, [
        h('button', { class: 'btn', type: 'button', id: 'hidden-empty-show', text: t('숨긴 PC {n}대 보기', { n }), data: { fk: 'hidden:show' }, on: { click: () => toggleHidden(true) } }),
        h('button', { class: 'btn', type: 'button', id: 'hidden-empty-restore', text: t('모두 다시 표시'), data: { fk: 'hidden:restore' }, on: { click: showAllHidden } }),
      ]),
    ]);
  }
  function renderList() {
    if (!S.loaded) return; // 첫 응답 전에는 정적 스켈레톤 유지
    closeRowMenu();
    const fk = document.activeElement && document.activeElement.dataset ? document.activeElement.dataset.fk : null;
    const ids = hiddenIds();
    const list = filtered();
    const shown = list.filter((p) => !isHidden(p, ids));
    const tucked = list.filter((p) => isHidden(p, ids)); // 숨긴 PC 중 검색어와 일치하는 것
    const hiddenTotal = S.peers.filter((p) => isHidden(p, ids)).length;
    if (!hiddenTotal) S.hiddenOpen = false;
    const open = S.hiddenOpen, searching = !!S.q.trim();
    const allHidden = !open && !searching && hiddenTotal > 0 && hiddenTotal === S.peers.length;
    const nodes = shown.map((p) => peerRow(p, false));
    if (open && tucked.length) nodes.push(h('li', { class: 'hidden-cap', id: 'hidden-cap', text: t('숨긴 PC {n}대', { n: tucked.length }) }), ...tucked.map((p) => peerRow(p, true)));
    if (allHidden) nodes.push(hiddenEmpty(hiddenTotal));
    $('#list').replaceChildren(...nodes);
    $('#list').setAttribute('aria-busy', 'false');
    if (fk) { const el = Array.from(document.querySelectorAll('[data-fk]')).find((x) => x.dataset.fk === fk); if (el && !el.disabled) el.focus(); }
    // 숨긴 PC 가 없으면 이전과 같은 "보이는 수 / 전체" · 접혀 있으면 숨긴 PC 는 양쪽에서 모두 빠짐
    const rows = shown.length + (open ? tucked.length : 0);
    $('#count').textContent = t('{n} / {total}대', { n: rows, total: S.peers.length - (open ? 0 : hiddenTotal) });
    const none = !S.peers.length || (!rows && !allHidden);
    $('#empty').hidden = !none;
    $('#list').hidden = none;
    $('.thead').hidden = none || allHidden;
    if (none) {
      const noPeers = !S.peers.length;
      $('#empty-title').textContent = noPeers ? t('연결할 PC가 없습니다') : t('검색 결과 없음');
      $('#empty-steps').hidden = !noPeers;
      $('#empty-refresh').textContent = noPeers ? t('새로고침') : t('검색 지우기');
    }
    // 바닥 줄: 숨긴 PC 가 없으면 숨김 · 모두 숨긴 안내가 떠 있으면 같은 버튼이 거기 있으므로 숨김
    const bar = $('#hidden-bar'), toggle = $('#hidden-toggle'), restoreAll = $('#hidden-restore-all');
    const setText = (el, text) => { if (el.textContent !== text) el.textContent = text; };
    bar.hidden = !hiddenTotal || allHidden;
    setText(toggle, open ? t('숨긴 PC 접기') : searching && tucked.length ? t('검색어와 일치하는 숨긴 PC {n}대 보기', { n: tucked.length }) : t('숨긴 PC {n}대 보기', { n: hiddenTotal }));
    toggle.setAttribute('aria-expanded', String(open));
    setText(restoreAll, t('모두 다시 표시'));
    restoreAll.hidden = !open;
    syncBusyTimer();
  }
  /* ---------- 목록에서 PC 숨기기 ---------- */
  function adoptPrefs(next) {
    if (next && S.app) S.app.uiPreferences = next;
    renderList();
  }
  const lost = () => { const el = document.activeElement; return !el || el === document.body || !!el.closest('[hidden]'); };
  function toggleHidden(open) {
    S.hiddenOpen = open == null ? !S.hiddenOpen : !!open;
    renderList();
    // 눌렀던 버튼이 사라졌으면(안내 ↔ 바닥 줄) 같은 일을 하는 버튼으로 포커스를 옮김
    if (lost()) ($('#hidden-bar').hidden ? $('#hidden-empty-show') : $('#hidden-toggle'))?.focus({ preventScroll: true });
    if (!S.hiddenOpen) return;
    const rows = TD.$$('#list > .prow.is-hidden');
    (rows[Math.min(rows.length, 3) - 1] || $('#hidden-cap'))?.scrollIntoView({ block: 'nearest' });
  }
  // 숨기기 계열은 한 번에 하나만 (실행 취소가 다른 저장과 엇갈리지 않게) · 실패는 토스트로
  let hideBusy = false;
  const guarded = (fn) => async (...args) => {
    if (hideBusy) return;
    hideBusy = true;
    try { await fn(...args); } catch (e) { TD.toast(ipc.errText(e), 'err', { key: 'peer-hide' }); } finally { hideBusy = false; }
  };
  // [실행 취소]는 늘 마지막 숨기기 작업 하나만 가리킴 — 새 작업이 생기면 이전 토스트의 버튼은 닫음
  let undoToast = null;
  function hideNote(msg, undo) {
    if (undoToast) undoToast.close();
    undoToast = TD.toast(msg, 'ok', undo ? {
      key: 'peer-hide', ms: 8000,
      action: { label: t('실행 취소'), run: guarded(async () => { undoToast = null; await undo(); TD.toast(t('실행 취소했습니다'), 'info', { key: 'peer-hide' }); }) },
    } : { key: 'peer-show' });
  }
  const hideFull = () => TD.toast(t('숨긴 PC가 너무 많아 더 숨길 수 없습니다 · 일부를 다시 표시한 뒤 시도하세요'), 'warn', { key: 'peer-hide' });
  const hidePeer = guarded(async (p) => {
    const rows = () => TD.$$('#list > .prow:not(.is-hidden)');
    const at = rows().findIndex((li) => li.dataset.peer === p.peerId);
    adoptPrefs(await ipc.setPeerHidden(p.peerId, true));
    if (!hiddenIds().includes(p.peerId)) { hideFull(); return; }
    if (at >= 0 && lost()) { const left = rows(); (left[at] || left[at - 1] || $('#hidden-empty-show') || $('#hidden-toggle'))?.focus({ preventScroll: true }); }
    hideNote(t('{name}을(를) 목록에서 숨겼습니다', { name: nameOf(p) }), async () => adoptPrefs(await ipc.setPeerHidden(p.peerId, false)));
  });
  const showPeer = guarded(async (p) => {
    const buttons = () => TD.$$('#list > .prow.is-hidden .acts .btn');
    const at = buttons().findIndex((b) => b.dataset.fk === p.peerId + ':unhide');
    adoptPrefs(await ipc.setPeerHidden(p.peerId, false));
    if (lost()) { const left = buttons(); (left[at] || left[at - 1] || $('#list li[data-peer="' + CSS.escape(p.peerId) + '"]'))?.focus({ preventScroll: true }); }
    hideNote(t('{name}을(를) 목록에 다시 표시합니다', { name: nameOf(p) }));
  });
  /* 지금 보이는 오프라인 PC 를 한 번에 숨김 — [실행 취소]는 누르기 직전의 숨김 목록으로 되돌림 */
  const hideOffline = guarded(async () => {
    const before = hiddenIds().slice();
    const ids = offlineVisible().map((p) => p.peerId);
    if (!ids.length) return;
    adoptPrefs(await ipc.setHiddenPeers(before.concat(ids)));
    const now = hiddenIds();
    const n = ids.filter((id) => now.includes(id)).length;
    if (!n) { hideFull(); return; }
    hideNote(t('오프라인 PC {n}대를 숨겼습니다', { n }), async () => adoptPrefs(await ipc.setHiddenPeers(before)));
  });
  const showAllHidden = guarded(async () => {
    const before = hiddenIds().slice();
    const n = S.peers.filter((p) => isHidden(p, before)).length;
    if (!before.length) return;
    adoptPrefs(await ipc.setHiddenPeers([]));
    if (lost()) $('#list > .prow')?.focus({ preventScroll: true });
    hideNote(t('숨긴 PC {n}대를 모두 다시 표시합니다', { n }), async () => adoptPrefs(await ipc.setHiddenPeers(before)));
  });
  /* 연결 대기 행: 목록을 다시 그리지 않고 단계 문구 · 막대만 제자리 갱신(포커스 · 버튼 유지) */
  let busyTimer = 0;
  function hasConnecting() {
    for (const r of S.rows.values()) if (r.phase === 'connecting') return true;
    return false;
  }
  function syncBusyTimer() {
    const need = hasConnecting();
    if (need && !busyTimer) busyTimer = setInterval(tickBusy, 250);
    else if (!need && busyTimer) { clearInterval(busyTimer); busyTimer = 0; }
  }
  function tickBusy() {
    let active = false;
    for (const [id, r] of S.rows) {
      if (r.phase !== 'connecting') continue;
      active = true;
      const li = document.querySelector(`#list li[data-peer="${CSS.escape(id)}"]`);
      if (!li) continue;
      const st = li.querySelector('.st-t');
      if (st) { const s = stageText(r); if (st.textContent !== s) st.textContent = s; }
      const bar = li.querySelector('.prog');
      if (r.stage === 'approval') {
        if (bar) bar.value = Number(progVal(r));
        else li.append(progEl(r));
      } else if (bar) bar.remove();
    }
    if (!active && busyTimer) { clearInterval(busyTimer); busyTimer = 0; }
  }
  function renderSelf() {
    const tn = S.app && S.app.tailnet, host = S.app && S.app.host;
    const el = $('#self');
    const ip = (tn && tn.selfIp) || '100.—.—.—';
    const listening = host?.enabled && !!host.bindIp;
    $('#self-dot').className = 'dot ' + (!tn || !tn.running ? 'err' : listening ? 'ok' : '');
    $('#self-ip').textContent = ip;
    el.dataset.tip = !tn || !tn.running ? t('Tailscale이 실행 중이 아닙니다')
      : t('내 PC {host} · {tailnet}', { host: tn.selfHostName || '', tailnet: tn.tailnetName || '' }) + '\n'
        + (listening ? t('수신 대기 {addr} · LAN 미노출', { addr: host.bindIp + ':' + host.port }) + (host.firewallRuleActive ? '' : ' · ' + t('방화벽 규칙 꺼짐'))
          : host?.enabled ? t('수신 주소 확인 중')
          : host && host.firewallRuleActive ? t('원격 허용 꺼짐 · 방화벽 규칙만 켜져 있어 다른 PC가 연결할 수 없습니다') : t('원격 허용 꺼짐 — 설정 › 호스트 보안'));
    el.setAttribute('aria-label', t('내 Tailscale IP {ip}', { ip }) + ', ' + (listening ? t('원격 허용 켜짐') : host?.enabled ? t('수신 주소 확인 중') : t('원격 허용 꺼짐')));
    // 설정 경고 = ⚙ 주황 점
    const w = Object.values(TD.settings.warnings(S.app));
    const sb = $('#settings-btn');
    sb.classList.toggle('warn', w.length > 0);
    sb.dataset.tip = w.length ? t('설정') + ' · ' + w[0] : t('설정 · Ctrl+,');
  }
  function renderNotice() {
    const b = $('#notice');
    const tn = S.app && S.app.tailnet;
    let msg = null, detail = null;
    if (S.notice) { msg = t(S.notice.msg); detail = S.notice.tip; }
    else if (tn && !tn.installed) { msg = t('Tailscale이 설치되어 있지 않습니다'); detail = t('tailscale.com에서 Windows 클라이언트를 설치하고 로그인하세요.'); }
    else if (tn && !tn.running) { msg = t('Tailscale이 실행 중이 아닙니다'); detail = tn.warning || t('Tailscale 앱에서 연결을 켜 주세요.'); }
    else if (tn && tn.warning) { msg = t('Tailscale 경고'); detail = tn.warning; }
    b.hidden = !msg;
    if (!msg) return;
    b.replaceChildren(TD.icon('warn'), h('span', { class: 'n-msg grow' }, [h('strong', { class: 'ell', text: msg }), detail ? h('span', { text: detail }) : null]),
      h('button', { class: 'btn ghost sm', type: 'button', on: { click: retry } }, [TD.icon('retry', true), t('다시 시도')]));
  }


  /* ---------- v1.1 "내 PC에 연결 중" 라이브 띠 (#host-live) ----------
   * 노드는 한 번만 만들고 글자 · 속성만 바꿉니다 → 버튼 포커스 유지 · aria-live 는 바뀐 글자만 읽음. */
  const HL = { el: null, busy: new Set() };
  function buildHostLive() {
    const box = $('#host-live');
    const privacy = h('button', { class: 'btn sm', type: 'button', id: 'host-privacy-btn', attrs: { 'aria-pressed': 'false' }, on: { click: toggleHostPrivacy } }, [TD.icon('eye-off', true), h('span', { class: 'hl-btn-t' })]);
    const disc = h('button', { class: 'btn sm danger', type: 'button', id: 'host-disconnect-btn', on: { click: disconnectHost } }, [TD.icon('disconnect', true), h('span', { class: 'hl-btn-t' })]);
    HL.el = {
      box, privacy, disc,
      dot: h('span', { class: 'dot hl-dot', attrs: { 'aria-hidden': 'true' } }),
      label: h('span', { class: 'hl-label' }),
      name: h('strong', { class: 'hl-name ell' }),
      ip: h('span', { class: 'hl-ip mono' }),
      mode: h('span', { class: 'hl-pill', id: 'host-live-mode' }),
      badges: h('span', { class: 'hl-badges', id: 'host-live-badges' }),
    };
    const e = HL.el;
    box.replaceChildren(
      h('div', { class: 'hl-main' }, [e.dot, h('span', { class: 'hl-who' }, [e.label, e.name, e.ip]), h('span', { class: 'hl-tags' }, [e.mode, e.badges])]),
      h('div', { class: 'hl-acts' }, [privacy, disc]),
    );
  }
  function renderHostLive() {
    const hs = hostSession();
    const box = $('#host-live');
    if (!hs || !S.loaded) { box.hidden = true; document.body.classList.remove('has-host'); return; }
    if (!HL.el) buildHostLive();
    const e = HL.el;
    const name = nameById(hs.peerId, hs.peerName);
    const reconnecting = hs.state === 'reconnecting', paused = !!hs.privacyPaused;
    const set = (el, text) => { if (el.textContent !== text) el.textContent = text; };
    box.hidden = false;
    document.body.classList.add('has-host');
    box.classList.toggle('paused', paused);
    box.setAttribute('aria-label', t('내 PC에 연결 중') + ' · ' + name);
    e.dot.className = 'dot hl-dot ' + (reconnecting || paused ? 'warn' : 'ok');
    set(e.label, t('내 PC에 연결 중'));
    set(e.name, name);
    e.name.dataset.tip = name !== TD.safeDisplay(hs.peerName) ? name + ' (' + TD.safeDisplay(hs.peerName) + ')' : name;
    set(e.ip, TD.safeDisplay(hs.peerIp || ''));
    set(e.mode, hs.viewOnly ? t('보기 전용') : t('원격 제어'));
    e.mode.className = 'hl-pill ' + (hs.viewOnly ? 'view' : 'ctl');
    e.mode.dataset.tip = hs.viewOnly ? t('이 PC가 내 PC 화면을 보고 있습니다 (보기 전용)') : t('이 PC가 내 PC를 원격 제어하고 있습니다');
    // 상태 배지: 달라졌을 때만 다시 만듦
    const badges = [
      paused ? ['paused', t('화면 가림 중'), 'warn', t('이 PC에 내 화면을 보여 주지 않고 입력도 받지 않습니다')] : null,
      hs.hostCurtainActive ? ['curtain', t('내 화면 가려짐'), 'vio', t('상대가 이 PC의 모니터를 가렸습니다 · Ctrl+Alt+Shift+Esc로 바로 해제할 수 있습니다')] : null,
      reconnecting ? ['reconnecting', t('재연결 중'), 'warn', t('연결이 잠시 끊겨 이 PC가 다시 연결되기를 기다리고 있습니다')] : null,
    ].filter(Boolean);
    const sig = badges.map((b) => b[0] + ':' + b[1]).join('|');
    if (e.badges.dataset.sig !== sig) {
      e.badges.dataset.sig = sig;
      e.badges.replaceChildren(...badges.map(([key, text, tone, tip]) => { const b = TD.badge(text, tone, tip); b.dataset.badge = key; return b; }));
    }
    const pBusy = HL.busy.has('privacy'), dBusy = HL.busy.has('disconnect');
    const pLabel = paused ? t('다시 보이기') : t('화면 가리기');
    set($('.hl-btn-t', e.privacy), pLabel);
    TD.setIcon(e.privacy, paused ? 'eye' : 'eye-off');
    e.privacy.setAttribute('aria-pressed', String(paused));
    e.privacy.setAttribute('aria-label', paused ? t('{name}에게 내 화면 다시 보이기', { name }) : t('{name}에게 내 화면 가리기', { name }));
    e.privacy.dataset.tip = paused ? t('상대에게 내 화면을 다시 보여 주고 입력을 받습니다') : t('연결은 유지한 채 상대에게 내 화면을 숨기고 입력을 막습니다 · Ctrl+Alt+Shift+P');
    e.privacy.disabled = pBusy || dBusy;
    if (pBusy) e.privacy.setAttribute('aria-busy', 'true'); else e.privacy.removeAttribute('aria-busy');
    set($('.hl-btn-t', e.disc), t('연결 끊기'));
    e.disc.setAttribute('aria-label', t('{name} 연결 끊기', { name }));
    e.disc.dataset.tip = t('내 PC에 들어온 원격 연결을 바로 끊습니다');
    e.disc.disabled = dBusy;
    if (dBusy) e.disc.setAttribute('aria-busy', 'true'); else e.disc.removeAttribute('aria-busy');
  }
  /* 수신 세션 스냅숏 반영 (이벤트 · 커맨드 응답 · get_app_state 공용) */
  function adoptHostSession(info, announce) {
    if (!S.app) return;
    const prev = hostSession();
    const next = info && info.state !== 'disconnected' ? Object.assign({}, info, { isHost: true }) : null;
    S.app.hostSession = next;
    if (S.app.activeSession && prev && S.app.activeSession.sessionId === prev.sessionId) S.app.activeSession = next;
    if (announce && prev && !next) TD.toast(t('{name} 연결이 끝났습니다 · 내 PC 원격 제어 종료', { name: nameById(prev.peerId, prev.peerName) }), 'info', { key: 'host-ended' });
    else if (announce && next && !prev) TD.toast(t('{name}이(가) 내 PC에 연결했습니다', { name: nameById(next.peerId, next.peerName) }), 'info', { key: 'host-started' });
    renderHostLive(); renderList();
  }
  async function toggleHostPrivacy() {
    const hs = hostSession();
    if (!hs || HL.busy.size) return;
    const want = !hs.privacyPaused;
    HL.busy.add('privacy'); renderHostLive();
    try {
      const next = await ipc.setHostPrivacyPaused(want);
      HL.busy.delete('privacy');
      // null = 그 사이 세션이 끝남 → 스냅숏으로 다시 맞춤
      if (next) adoptHostSession(next, false); else await syncSessions();
      if (next) TD.toast(want ? t('상대에게 내 화면을 가렸습니다 · 입력도 받지 않습니다') : t('상대에게 내 화면을 다시 보여 줍니다'), 'ok', { key: 'host-privacy' });
    } catch (e) {
      HL.busy.delete('privacy');
      TD.toast(t('화면 가리기를 바꾸지 못했습니다') + ' · ' + ipc.errText(e), 'err', { key: 'host-privacy' });
    }
    renderHostLive();
    if (HL.el && !HL.el.box.hidden && document.activeElement === document.body) HL.el.privacy.focus({ preventScroll: true });
  }
  async function disconnectHost() {
    const hs = hostSession();
    if (!hs || HL.busy.has('disconnect')) return;
    const name = nameById(hs.peerId, hs.peerName);
    HL.busy.add('disconnect'); renderHostLive();
    try {
      await ipc.disconnectHostSession();
      HL.busy.delete('disconnect');
      // false = 이미 끊김. 어느 쪽이든 이 세션은 끝난 것으로 표시하고 스냅숏으로 확인
      if (hostSession() && hostSession().sessionId === hs.sessionId) adoptHostSession(null, false);
      TD.toast(t('{name} 연결을 끊었습니다', { name }), 'ok', { key: 'host-ended' });
      syncSessions();
    } catch (e) {
      HL.busy.delete('disconnect');
      TD.toast(t('연결을 끊지 못했습니다') + ' · ' + ipc.errText(e), 'err', { key: 'host-ended' });
      renderHostLive();
    }
  }

  /* ---------- 데이터 ---------- */
  function applyPrefs(p, fromEvent) {
    if (!p) return;
    if (S.app) {
      const next = Object.assign({}, p);
      if (fromEvent && next.fileReceiveDir == null && S.app.uiPreferences && S.app.uiPreferences.fileReceiveDir) {
        next.fileReceiveDir = S.app.uiPreferences.fileReceiveDir;
      }
      S.app.uiPreferences = next;
    }
    ipc.applyTheme(p.theme);
    if (p.language && TD.i18n.pref !== p.language) TD.i18n.setPref(p.language);
  }
  let recoveryNotified = false;
  function showRecovery(host) {
    const r = host?.recovery;
    if (recoveryNotified || !(r?.enableHost || r?.resetPin || r?.reauthorizeDevices)) return;
    recoveryNotified = true;
    TD.toast(t('업데이트 후 호스트 보안 설정을 다시 확인하세요.'), 'info', {
      key: 'host-recovery', ms: 8000, action: { label: t('설정'), run: () => TD.settings.open('host') }
    });
  }
  async function load() {
    try {
      S.app = await ipc.getAppState();
      S.peers = S.app.tailnet.peers || [];
      if (S.app.uiPreferences) applyPrefs(S.app.uiPreferences);
      showRecovery(S.app.host);
      adoptViewerSessions();
      syncApprovals(S.app.pendingApprovals || []);
    } catch (e) {
      S.notice = { msg: '앱 상태를 불러오지 못했습니다', tip: ipc.errText(e) };
    }
    S.loaded = true;
    document.body.classList.remove('is-loading');
    renderAll();
  }
  let refreshSeq = 0;
  async function refresh(quiet) {
    const seq = ++refreshSeq;
    try {
      const tn = await ipc.refreshPeers();
      if (seq !== refreshSeq) return;
      S.notice = null;
      applyTailnet(tn);
      if (!quiet) TD.toast(t('목록 갱신 · {n}대', { n: S.peers.length }), 'ok', { key: 'refresh' });
    } catch (e) {
      if (seq !== refreshSeq) return;
      S.notice = { msg: 'Tailscale 응답 없음', tip: ipc.errText(e) };
    }
    renderNotice();
  }
  function applyTailnet(tn) {
    if (!tn) return;
    if (S.app) {
      const old = S.app.tailnet;
      S.app.tailnet = tn;
      if (old?.tailnetName !== tn.tailnetName || old?.selfPeerId !== tn.selfPeerId) {
        if (S.app.deviceAccess) S.app.deviceAccess.remembered = [];
        refreshDeviceAccess();
      }
    }
    S.peers = tn.peers || [];
    renderSelf(); renderNotice(); renderList();
  }
  async function retry() {
    if (!ipc.isTauri && TD.mock) TD.mock.recover();
    await refresh(false);
  }
  /* 발신(뷰어) 세션만 행에 반영 */
  function viewerSessionsOf(app) {
    if (!app) return [];
    if (Array.isArray(app.viewerSessions)) return app.viewerSessions;
    return app.viewerSessions === undefined && app.activeSession ? [app.activeSession] : [];
  }
  function adoptViewerSessions() {
    const liveIds = new Set();
    for (const info of viewerSessionsOf(S.app)) {
      if (info && (info.state === 'connected' || info.state === 'reconnecting')) {
        markLive(info);
        liveIds.add(info.peerId);
      }
    }
    for (const [peerId, r] of S.rows) {
      if (r.phase === 'live' && !liveIds.has(peerId)) {
        r.phase = 'idle';
        r.stage = null;
        r.sessionId = null;
        r.openIds = [];
      }
    }
  }
  const isHostSession = (info) => !!(S.app && S.app.hostSession && info && S.app.hostSession.sessionId === info.sessionId);
  async function syncSessions() {
    try {
      const app = await ipc.getAppState();
      if (S.app) Object.assign(S.app, { hostSession: app.hostSession, viewerSessions: app.viewerSessions, activeSession: app.activeSession, deviceAccess: app.deviceAccess });
      else S.app = app;
      adoptViewerSessions();
      renderHostLive();
      renderList();
    } catch (e) { /* 다음 이벤트 · 새로고침에서 복구 */ }
  }
  function markLive(info) {
    const r = row(info.peerId);
    r.phase = 'live'; r.sessionId = info.sessionId; r.stage = null;
    if (Array.isArray(info.openMonitorIds)) r.openIds = info.openMonitorIds.slice();
    return r;
  }
  function renderAll() { renderSelf(); renderNotice(); renderHostLive(); renderList(); }

  /* ---------- #13 화면 배치 프리셋 ---------- */
  function readLastLayout(peerId) {
    const saved = TD.peerSetting(LAST_LAYOUT_KEY, peerId);
    const mode = typeof saved === 'string' ? saved : saved?.mode;
    if (!['primary', 'split', 'allWindows'].includes(mode)) return null;
    const ids = Array.isArray(saved.ids) ? [...new Set(saved.ids.filter(Number.isInteger))] : [];
    return { mode, ids, screens: saved.screens, inventory: saved.inventory };
  }
  function presetOf(p) { const v = (prefs().peerConnectPresets || {})[p.peerId]; return PRESETS.some((x) => x.value === v) ? v : 'primary'; }
  async function savePreset(p, v) {
    const cur = prefs();
    const map = Object.assign({}, cur.peerConnectPresets || {});
    if (map[p.peerId] === v || (!map[p.peerId] && v === 'primary')) return;
    delete map[p.peerId];
    map[p.peerId] = v;
    const keys = Object.keys(map);
    while (keys.length > 64) delete map[keys.shift()]; // state.rs 상한 64건 — 오래된 것부터
    try { const r = await ipc.updateUiPreferences(Object.assign({}, cur, { peerConnectPresets: map })); if (r && S.app) S.app.uiPreferences = r; }
    catch (e) { /* 프리셋 저장 실패는 연결을 막지 않음 */ }
  }
  /* 연결 뒤 배치 적용: 기본 = 주 모니터 1창 · 스플릿 = 최대 4개 1창 · 모니터별 창 = 모니터마다 창 · 마지막 = 이 PC 의 마지막 배치 */
  /* 반환: 실제로 연 창 수 (0 이면 예외 · 부분 성공은 성공으로 · 모니터 0개면 대기 창 하나) */
  async function openLayout(info, preset, peerId, alive) {
    const last = preset === 'last' ? readLastLayout(peerId) : null;
    const { kind, ids, fallback } = TD.layout.initial(peerId, info.monitors || [], preset, last);
    const openDefault = async (reason) => {
      if (!alive()) return 0;
      const sent = TD.layout.notify(peerId, info.sessionId, reason);
      try {
        // Resolve the active display in the backend, even if another monitor
        // was removed after the handshake or no display is attached yet.
        await ipc.openViewerWindow(info.sessionId, null);
      } catch (error) {
        TD.layout.notify(peerId, info.sessionId, null);
        throw error;
      }
      if (!sent) TD.toast(t(TD.layout.noticeText(reason)), 'info', { key: 'layout-fallback' });
      return 1;
    };
    if (fallback) return openDefault(fallback);
    if (last && ids.length > 1 && !info.capabilities?.includes('multiMonitorStream')) return openDefault('unavailable');
    if (kind === 'allWindows') {
      let n = 0, error = null;
      for (const mid of ids) {
        if (!alive()) return n;
        try { await ipc.openViewerWindow(info.sessionId, mid); n += 1; }
        catch (e) {
          if (!n && last) return openDefault('unavailable');
          error = e;
        }
      }
      if (!n && error) throw error;
      if (error) TD.toast(t('일부 모니터 창을 열지 못했습니다') + ' · ' + ipc.errText(error), 'warn', { key: 'open-partial' });
      return n;
    }
    try {
      if (kind === 'split') await ipc.openViewerWindow(info.sessionId, null, ids);
      else await ipc.openViewerWindow(info.sessionId, ids[0] ?? null);
    } catch (error) {
      if (last) return openDefault('unavailable');
      throw error;
    }
    return 1;
  }

  /* ---------- 연결 대화상자: 승인 요청 우선 · [무인 PIN으로 연결] 스위치가 PIN 입력을 펼침 · [화면 배치] 한 줄 ---------- */
  // A failed proof must not be automatically retried every time the user
  // reopens this dialog. Bind the warning to this record, not all future grants.
  const rejectedAccess = new Map();
  const needsAuthentication = item => !!item && rejectedAccess.get(item.peerId) === item.expiresAtUnix;
  function savedFor(p) {
    return S.app?.deviceAccess?.remembered?.find((item) => item.peerId === p.peerId && item.expiresAtUnix * 1000 > Date.now());
  }
  let accessRevision = 0;
  async function refreshDeviceAccess() {
    const rev = ++accessRevision;
    try {
      const snapshot = await ipc.getAppState();
      if (!S.app || rev !== accessRevision) return;
      S.app.deviceAccess = snapshot.deviceAccess;
      renderList();
      TD.settings.render();
    } catch (_) { /* A missing snapshot cannot grant permission. */ }
  }
  function rememberCheck(input, title, detail) {
    const label = input.id + '-title', hint = input.id + '-hint';
    input.setAttribute('aria-labelledby', label);
    input.setAttribute('aria-describedby', hint);
    return h('label', { class: 'remember-check', data: { tip: detail, tipPos: 'top' } }, [
      input, h('span', { id: label, text: title }), h('small', { id: hint, class: 'sr-only', text: detail }),
    ]);
  }
  // Consent belongs to a single connection attempt. Only a negotiated offer
  // after successful authentication may be exchanged for a saved grant.
  async function applyRemember(info, requested, alive) {
    const unavailable = () => TD.toast(t('이번에만 연결합니다. 상대 PC의 24시간 인증 유지 설정과 승인 여부를 확인하세요.'), 'info', { key: 'remember-unavailable' });
    if (!info.capabilities?.includes('rememberDevice')) {
      if (requested) TD.toast(t('상대 PC가 24시간 인증 유지를 지원하지 않아 이번에만 연결합니다.'), 'info', { key: 'remember-unavailable' });
      return;
    }
    if (!requested) {
      ipc.rememberDevice(info.sessionId, false).catch(() => {});
      return;
    }
    const until = await ipc.getDeviceAccess(info.sessionId);
    if (!alive()) return;
    if (!Number.isSafeInteger(until) || until * 1000 <= Date.now()) {
      ipc.rememberDevice(info.sessionId, false).catch(() => {});
      unavailable();
      return;
    }
    const expires = await ipc.rememberDevice(info.sessionId, true);
    if (!alive()) return;
    if (expires !== until || expires * 1000 <= Date.now()) {
      unavailable();
      return;
    }
    rejectedAccess.delete(info.peerId);
    TD.toast(t('인증을 유지합니다.') + ' · ' + TD.deviceTime(expires), 'ok', { key: 'remember-saved' });
    refreshDeviceAccess();
  }
  function begin(p, viewOnly, pinRequired = false, layout = null, reauthenticate = false) {
    if (!pinRequired && TD.dialogOpen()) return;
    if (row(p.peerId).phase !== 'live' && liveRows().length >= MAX_VIEWER_PCS) { TD.toast(t('동시에 최대 {n}대까지 연결할 수 있습니다', { n: MAX_VIEWER_PCS }), 'warn'); return; }
    const saved = savedFor(p);
    if (needsAuthentication(saved)) reauthenticate = true;
    const needsControl = saved?.viewOnly && !viewOnly;
    const locked = !!p.screenLocked || pinRequired;
    let useSaved = !!saved && !locked && !reauthenticate && !needsControl;
    let usePin = pinRequired || !!p.unattendedReady;
    let preset = layout || presetOf(p);
    const noteId = 'pin-hint-' + p.peerId;
    const input = h('input', { class: 'field', type: 'password', attrs: { inputmode: 'numeric', autocomplete: 'off', maxlength: '12', placeholder: t('숫자 6~12자리'), 'aria-label': t('{name} 무인 PIN', { name: nameOf(p) }), 'aria-describedby': noteId } });
    const err = h('div', { class: 'err-msg', attrs: { 'aria-live': 'polite' } });
    const pinBox = h('div', { class: 'conn-pin', hidden: !usePin }, [input, h('span', { class: 'note', id: noteId, text: t('상대 PC에 설정된 PIN · 5회 틀리면 잠깁니다') })]);
    const goBtn = h('button', { class: 'btn dlg primary', type: 'button', on: { click: () => go() } });
    const lede = h('p', { class: 'lede' });
    const remember = h('input', { type: 'checkbox', id: 'remember-viewer', disabled: locked,
      attrs: { autocomplete: 'off' } });
    const rememberRow = rememberCheck(remember, t('24시간 인증 유지'), '');
    const sync = () => {
      const hasPrevious = !!savedBox && !savedBox.hidden && !useSaved;
      savedBox?.classList.toggle('previous', hasPrevious);
      lede.hidden = hasPrevious;
      rememberRow.hidden = useSaved;
      const hint = remember.disabled
        ? t('잠금 또는 로그인 화면에서는 인증을 유지할 수 없습니다.')
        : usePin ? t('상대 PC의 설정 › 호스트 보안에서 허용하면 같은 계정으로 다시 연결할 때 PIN 입력을 건너뜁니다.')
          : t('상대 PC의 설정 › 호스트 보안에서 허용하고 연결 승인 시에도 선택해야 합니다.');
      rememberRow.dataset.tip = hint;
      $('small', rememberRow).textContent = hint;
      if (remember.disabled) rememberRow.tabIndex = 0;
      pinBox.hidden = useSaved || !usePin;
      modeRow.hidden = useSaved;
      goBtn.textContent = useSaved ? t('연결') : usePin ? t('PIN으로 연결') : t('승인 요청');
      lede.textContent = useSaved ? t('기억한 권한으로 연결합니다.') : pinRequired ? t(TD.i18n.CODES['auth.pinRequired']) : usePin ? t('PIN이 맞으면 승인 없이 바로 연결합니다.') : t('상대 PC 앞 사용자가 30초 안에 허용하면 연결됩니다.');
    };
    const sw = TD.switchBtn(usePin, t('무인 PIN으로 연결'), (on) => { input.value = ''; usePin = on; sw.setAttribute('aria-checked', String(on)); err.textContent = ''; sync(); if (on) input.focus(); }, { disabled: pinRequired });
    const modeRow = h('div', { class: 'conn-mode' }, [h('span', { class: 'lbl', text: t('무인 PIN으로 연결') }), sw]);
    const forget = async () => {
      try {
        await ipc.forgetDevice(saved.id);
        rejectedAccess.delete(p.peerId);
        ++accessRevision;
        S.app.deviceAccess.remembered = S.app.deviceAccess.remembered.filter(other => other.id !== saved.id);
        useSaved = false;
        savedBox.hidden = true;
        sync(); renderList();
        TD.toast(t('이 PC에서 접속 기억을 삭제했습니다.'), 'ok');
      } catch (e) { err.textContent = ipc.errText(e); }
    };
    const savedDetail = h('span');
    // The locked desktop needs its own PIN. Leave an existing grant untouched
    // for the next unlocked connection and avoid offering it on this one.
    const savedBox = saved && !locked ? h('div', { class: 'remember-box' }, [
      savedDetail,
      h('span', { class: 'remember-actions' }, [
        useSaved ? h('button', { class: 'btn sm', type: 'button', text: t('다시 인증'), on: { click: (ev) => { useSaved = false; ev.currentTarget.hidden = true; sync(); (usePin ? input : goBtn).focus(); } } }) : null,
        h('button', { class: 'btn sm', type: 'button', text: t('기억 삭제'), on: { click: forget } }),
      ]),
    ]) : null;
    const updateExpiry = () => {
      if (!savedBox || savedBox.hidden) return;
      savedDetail.textContent = reauthenticate ? t(TD.i18n.CODES['auth.rememberExpired'])
        : TD.deviceScope(saved.viewOnly) + ' · ' + (needsControl
          ? t('제어하려면 새 승인을 받거나 무인 PIN으로 인증하세요.')
          : TD.deviceTime(saved.expiresAtUnix));
      if (saved.expiresAtUnix * 1000 <= Date.now()) {
        useSaved = false;
        savedBox.hidden = true;
        sync();
        err.textContent = t(TD.i18n.CODES['auth.rememberExpired']);
      }
    };
    updateExpiry();
    const timer = savedBox ? setInterval(updateExpiry, 1000) : null;
    const segWrap = h('span', { class: 'conn-seg' });
    const renderSeg = () => {
      const last = readLastLayout(p.peerId);
      const lastLabel = last ? (PRESETS.find((y) => y.value === last.mode) || PRESETS[0]).label : null;
      const g = TD.seg(t('화면 배치'), PRESETS.map((x) => ({ value: x.value, label: t(x.label), tip: x.value === 'last' && lastLabel ? t(x.tip) + ' · ' + t(lastLabel) : t(x.tip) })), preset, (v) => {
        preset = v; renderSeg(); const b = segWrap.querySelector(`[data-v="${v}"]`); if (b) b.focus();
      });
      g.id = 'conn-layout-seg';
      segWrap.replaceChildren(g);
    };
    renderSeg();
    const go = () => {
      if (useSaved && saved.expiresAtUnix * 1000 <= Date.now()) { updateExpiry(); return; }
      const pin = input.value.trim();
      if (!useSaved && usePin && !/^\d{6,12}$/.test(pin)) { err.textContent = t('PIN은 숫자 6~12자리입니다'); input.focus(); return; }
      d.close('submit');
      savePreset(p, preset);
      const requested = !useSaved && !remember.disabled && remember.checked;
      connect(p, viewOnly, useSaved ? 'rememberedDevice' : usePin ? 'unattendedPin' : 'hostApprovalPopup', !useSaved && usePin ? pin : null, preset, requested);
    };
    input.addEventListener('keydown', (e) => { if (e.isComposing || e.keyCode === 229) return; if (e.key === 'Enter') go(); });
    sync();
    const pathText = p.connectionKind === 'direct' ? 'Direct' : p.connectionKind === 'derp' ? 'DERP' : t('경로 확인 중');
    const d = TD.dialog({
      onClose: () => { clearInterval(timer); input.value = ''; },
      title: viewOnly ? t('{name} · 보기 전용', { name: nameOf(p) }) : t('{name} 연결', { name: nameOf(p) }), size: 'sm', class: 'connect',
      body: h('div', { class: 'dlg-b' }, [
        h('div', { class: 'conn-peer' }, [h('span', { class: 'dot ' + (p.connectionKind === 'derp' ? 'vio' : 'ok'), attrs: { 'aria-hidden': 'true' } }), h('span', { class: 'mono', text: p.tailscaleIp }), h('span', { text: '· ' + (aliasOf(p.peerId) ? p.hostName + ' · ' : '') + pathText + (p.unattendedReady ? ' · ' + t('무인 PIN 설정됨') : '') })]),
        lede,
        savedBox, modeRow, pinBox,
        h('div', { class: 'conn-layout' }, [h('span', { class: 'lbl', text: t('화면 배치') }), segWrap]),
        err,
      ]),
      foot: h('div', { class: 'dlg-f' }, [
        rememberRow,
        h('button', { class: 'btn dlg ghost', type: 'button', text: t('취소'), on: { click: () => d.close('cancel') } }),
        goBtn,
      ]),
      initialFocus: !useSaved && usePin ? input : goBtn,
    });
  }
  function retryPeer(peerId, fallbackPeer, viewOnly) {
    const latest = S.peers.find((x) => x.peerId === peerId) || fallbackPeer;
    if (!latest) return;
    if (!latest.online) { TD.toast(t('{name} 오프라인', { name: nameOf(latest) }), 'warn'); return; }
    begin(latest, viewOnly);
  }
  async function connect(p, viewOnly, mode, pin, preset, requested) {
    const r = row(p.peerId);
    if (r.phase === 'connecting') return;
    // 단계는 tailnet://connect-stage 가 정함(onStage) — 클릭 직후는 "연결 중" (가짜 450ms 승인 대기 타이머 제거)
    Object.assign(r, { phase: 'connecting', stage: 'dial', mode, viewOnly, preset: preset || 'primary', error: null, cancelledAt: 0, startedAt: Date.now(), deadline: 0, total: APPROVAL_MS, sessionId: null, token: (r.token || 0) + 1 });
    syncBusyTimer();
    const token = r.token;
    const alive = () => r.token === token && r.phase === 'connecting';
    if (!ipc.isTauri && TD.mock) TD.mock.pendingWindow = window.open('about:blank', '_blank');
    renderList();
    let info = null;
    try {
      const h264Supported = await ipc.detectH264();
      if (!alive()) return;
      const handshake = ipc.connectPeer({ peerId: p.peerId, peerIp: p.tailscaleIp, port: null, mode, pin, viewOnly, h264Supported });
      pin = null;
      info = await handshake;
      if (!alive()) { ipc.disconnectSession(info.sessionId).catch(() => {}); return; }
      r.stage = 'open'; r.sessionId = info.sessionId; tickBusy();
    } catch (e) {
      if (!alive()) return;
      dropPendingWindow();
      // 지문 불일치는 백엔드 전용 코드만 (취소 · 탐색 실패 · 저장 오류를 불일치로 덮지 않음)
      const raw = ipc.rawErr(e);
      if (mode === 'rememberedDevice' && TD.i18n.code(raw) === 'auth.rememberExpired') {
        const rejected = savedFor(p);
        if (rejected) rejectedAccess.set(p.peerId, rejected.expiresAtUnix);
        Object.assign(r, { phase: 'idle', stage: null, error: null });
        renderList();
        if (!savedFor(p)) TD.toast(ipc.errText(e), 'warn', { key: 'remember-expired' });
        begin(p, viewOnly, false, r.preset, true);
        return;
      }
      if (TD.i18n.code(raw) === 'auth.pinRequired') {
        Object.assign(r, { phase: 'idle', stage: null, error: null });
        renderList();
        begin(p, viewOnly, true, r.preset);
        return;
      }
      const tofu = TD.i18n.code(raw) === 'tofu.mismatch' || /^tofu mismatch/i.test(raw);
      Object.assign(r, { phase: 'failed', stage: null, error: tofu ? t('인증서 지문 불일치 · 확인 필요') : ipc.errText(e) });
      if (!tofu) TD.toast(t('{name} 연결 실패', { name: nameOf(p) }) + ' · ' + ipc.errText(e), 'err', { key: 'connect-fail:' + p.peerId, action: { label: t('다시 시도'), run: () => retryPeer(p.peerId, p, viewOnly) } });
      renderList();
      return;
    }
    if (mode !== 'rememberedDevice') {
      try {
        const matches = info.peerId === p.peerId && info.viewOnly === viewOnly;
        await applyRemember(info, requested && matches, alive);
      } catch (e) {
        if (!alive()) return;
        const previous = savedFor(p);
        if (previous) rejectedAccess.set(p.peerId, previous.expiresAtUnix);
        TD.toast(ipc.errText(e), 'warn', { key: 'remember-failed' });
      }
      if (!alive()) { ipc.disconnectSession(info.sessionId).catch(() => {}); return; }
    }
    let opened = 0, openErr = null;
    try { opened = await openLayout(info, r.preset, p.peerId, alive); } catch (e) { openErr = e; }
    if (!alive()) { if (!opened) ipc.disconnectSession(info.sessionId).catch(() => {}); return; }
    if (!opened) {
      // 창이 하나도 없으면 live 가 아님 → 세션 정리 + 실패 · [다시 시도]
      dropPendingWindow();
      ipc.disconnectSession(info.sessionId).catch(() => {});
      const msg = t('뷰어 창을 열 수 없습니다') + (openErr ? ' · ' + ipc.errText(openErr) : '');
      Object.assign(r, { phase: 'failed', stage: null, sessionId: null, error: msg });
      TD.toast(msg, 'err', { key: 'connect-fail:' + p.peerId, action: { label: t('다시 시도'), run: () => retryPeer(p.peerId, p, viewOnly) } });
      renderList();
      return;
    }
    markLive(info);
    renderList();
  }
  function dropPendingWindow() { if (TD.mock && TD.mock.pendingWindow) { TD.mock.pendingWindow.close(); TD.mock.pendingWindow = null; } }
  function cancel(p) {
    const r = row(p.peerId);
    const sid = r.sessionId;
    r.token = (r.token || 0) + 1;
    r.phase = 'idle'; r.stage = null; r.sessionId = null;
    r.cancelledAt = Date.now();
    // §11.2 실제 시도 취소(화면만 지우고 연결이 남던 문제) — 이미 세션이 생겼으면 그 세션만 정리
    ipc.cancelConnect(p.peerId).catch(() => {});
    if (sid) ipc.disconnectSession(sid).catch(() => {});
    dropPendingWindow();
    renderList();
    const btn = document.querySelector(`[data-fk="${CSS.escape(p.peerId + ':connect')}"]`);
    if (btn) btn.focus();
    TD.toast(t('{name} 연결을 취소했습니다', { name: nameOf(p) }));
  }
  function cancelLatest() {
    let best = null;
    for (const [id, r] of S.rows) if (r.phase === 'connecting' && (!best || r.startedAt > best.r.startedAt)) best = { id, r };
    if (!best) return false;
    const p = S.peers.find((x) => x.peerId === best.id);
    if (p) cancel(p);
    return true;
  }
  async function openViewer(sessionId) {
    try { await ipc.openViewerWindow(sessionId); } catch (e) { TD.toast(t('뷰어 창을 열 수 없습니다') + ' · ' + ipc.errText(e), 'err'); }
  }
  async function disconnect(p) {
    const r = row(p.peerId);
    const ids = (r.openIds || []).slice();
    try { await ipc.disconnectSession(r.sessionId); } catch (e) { /* 이미 종료 */ }
    for (const mid of ids.length ? ids : [null]) { try { await ipc.closeViewerWindow(r.sessionId, mid); } catch (e) { /* 이미 닫힘 */ } }
    r.phase = 'idle'; r.sessionId = null; r.openIds = [];
    renderList();
    TD.toast(t('{name} 연결 종료', { name: nameOf(p) }), 'ok');
  }

  /* ---------- §11.4 PC 별칭 미니 시트 ---------- */
  async function saveAlias(p, next) {
    const prefs = await ipc.setPeerAlias(p.peerId, next);
    if (prefs && S.app) S.app.uiPreferences = prefs;
    renderList();
    TD.toast(next ? t('별칭 저장 · {alias}', { alias: next }) : t('원래 이름으로 복원 · {host}', { host: p.hostName }), 'ok', { key: 'alias' });
  }
  function aliasSheet(p) {
    if (TD.dialogOpen()) return;
    const cur = aliasOf(p.peerId);
    const noteId = 'alias-note-' + p.peerId;
    const input = h('input', { class: 'field', id: 'alias-input', type: 'text', attrs: { maxlength: '48', autocomplete: 'off', spellcheck: 'false', placeholder: p.hostName, 'aria-label': t('{host} 별칭', { host: p.hostName }), 'aria-describedby': noteId } });
    input.value = cur || '';
    const err = h('div', { class: 'err-msg', attrs: { 'aria-live': 'polite' } });
    const saveBtn = h('button', { class: 'btn dlg primary', type: 'button', text: t('저장'), on: { click: () => save(input.value) } });
    const resetBtn = h('button', { class: 'btn dlg ghost alias-reset', type: 'button', text: t('원래 이름 복원'), disabled: !cur, on: { click: () => save(null) } });
    let busy = false;
    async function save(v) {
      if (busy) return;
      const val = v == null ? null : v.trim();
      if (val && (val.length > 48 || /[\u0000-\u001f\u007f]/.test(val))) { err.textContent = t('별칭은 1~48자로 입력하세요 · 제어 문자는 쓸 수 없습니다'); input.focus(); return; }
      const next = val && val !== p.hostName ? val : null; // 빈 값 · 원래 이름과 같음 = 별칭 삭제
      if (next === cur) { d.close('same'); return; }
      busy = true; saveBtn.disabled = true; resetBtn.disabled = true; saveBtn.setAttribute('aria-busy', 'true'); err.textContent = '';
      try {
        await saveAlias(p, next);
        d.close('saved');
        $('#list li[data-peer="' + CSS.escape(p.peerId) + '"]')?.focus({ preventScroll: true });
      } catch (e) {
        busy = false; saveBtn.disabled = false; resetBtn.disabled = !cur; saveBtn.removeAttribute('aria-busy');
        err.textContent = ipc.errText(e);
        input.focus();
      }
    }
    input.addEventListener('keydown', (e) => { if (e.isComposing || e.keyCode === 229) return; if (e.key === 'Enter') { e.preventDefault(); save(input.value); } });
    const d = TD.dialog({
      title: t('PC 별칭 설정'), size: 'sm', class: 'alias',
      body: h('div', { class: 'dlg-b' }, [
        h('div', { class: 'conn-peer' }, [h('span', { class: 'dot ' + (p.online ? 'ok' : ''), attrs: { 'aria-hidden': 'true' } }), h('strong', { class: 'ell', text: p.hostName }), h('span', { class: 'mono muted', text: p.tailscaleIp })]),
        input,
        h('p', { class: 'note', id: noteId, text: t('목록 · 검색 · 연결 창 · 뷰어 제목에 원래 이름 대신 표시됩니다 · 비우면 원래 이름') }),
        err,
      ]),
      foot: h('div', { class: 'dlg-f' }, [resetBtn, h('span', { class: 'grow' }), h('button', { class: 'btn dlg ghost', type: 'button', text: t('취소'), on: { click: () => d.close('cancel') } }), saveBtn]),
      initialFocus: input,
    });
    input.select();
  }

  /* ---------- 수신 승인 시트 (요청 발생 시에만) ---------- */
  /* 활성 · 대기 · 응답 완료 ID 를 함께 중복 제거 */
  function queueApproval(req) {
    if (!req || !req.requestId || S.answered.has(req.requestId) || (S.approvalReq && S.approvalReq.requestId === req.requestId) || S.approvals.some((a) => a.requestId === req.requestId)) return;
    S.approvals.push(req);
    nextApproval();
  }
  /* §11.2 get_pending_approvals 스냅숏 = 진실: 사라진 요청은 닫고(만료 · 취소) 새 요청은 큐에 */
  function syncApprovals(list) {
    if (!Array.isArray(list)) return;
    const ids = new Set(list.map((x) => x.requestId));
    S.approvals = S.approvals.filter((a) => ids.has(a.requestId));
    if (S.approvalReq && !ids.has(S.approvalReq.requestId) && S.approvalOpen) {
      const gone = S.approvalReq;
      S.answered.add(gone.requestId);
      S.approvalOpen.close('gone');
      TD.toast(t('{name} 연결 요청이 만료되었거나 취소되었습니다', { name: nameById(gone.peerId, gone.peerName) }), 'warn', { key: 'approval-gone' });
    }
    list.forEach(queueApproval);
  }
  let resyncAt = 0;
  async function resyncApprovals() {
    const now = performance.now();
    if (now - resyncAt < 400 || !S.loaded) return;
    resyncAt = now;
    try { syncApprovals(await ipc.getPendingApprovals()); } catch (e) { /* 구버전 백엔드: 이벤트에만 의존 */ }
  }
  function nextApproval() {
    if (S.approvalOpen || !S.approvals.length) return;
    const req = S.approvals.shift();
    // 단조 시계: 받은 순간의 잔여 시간에서 차감 (벽시계 변경 · 초 절삭 영향 최소)
    const remain0 = Math.min(APPROVAL_MS, Math.max(0, req.requestedAtUnix ? req.requestedAtUnix * 1000 + APPROVAL_MS - Date.now() : APPROVAL_MS));
    const t0 = performance.now();
    const left = () => Math.max(0, remain0 - (performance.now() - t0));
    if (left() <= 500) { S.answered.add(req.requestId); nextApproval(); return; }
    const who = nameById(req.peerId, req.peerName);
    const cd = h('span', { class: 'countdown mono', text: mmss(left()) });
    const remember = req.canRemember ? h('input', { type: 'checkbox', id: 'remember-host', attrs: { autocomplete: 'off' } }) : null;
    let answered = false;
    const answer = async (allow) => {
      if (answered) return;
      answered = true;
      S.answered.add(req.requestId);
      clearInterval(timer);
      d.close('answer');
      try {
        const permitRemember = allow && !!remember?.checked;
        const ok = await ipc.respondApproval(req.requestId, allow, permitRemember);
        if (permitRemember && ok) refreshDeviceAccess();
        // false = 누락 · 중복 · 만료 · 취소 → "허용됨"으로 오해하지 않게
        if (ok === false) { TD.toast(t('이미 만료되었거나 취소된 요청입니다'), 'warn', { key: 'approval-gone' }); resyncApprovals(); }
        else TD.toast(permitRemember ? t('{name} 연결 허용 · 상대도 선택해야 인증이 유지됩니다.', { name: who }) : allow ? t('{name} 연결 허용 (이번 1회)', { name: who }) : t('{name} 연결 거부', { name: who }), allow ? 'ok' : 'info');
      } catch (e) { TD.toast(ipc.errText(e), 'err'); }
    };
    const kv = (label, value, mono) => h('div', { class: 'kv' }, [h('span', { class: 'lbl', text: label }), h('span', { class: 'val' }, [value instanceof Node ? value : h('span', { class: (mono ? 'mono ' : '') + 'val-text ell', text: value })])]);
    // 오클릭 방지 — "허용"은 1.5초 동안 비활성(기본 포커스는 "거부")
    const allowBtn = h('button', { class: 'btn dlg primary', type: 'button', text: remember || req.viewOnly ? t('이번 한 번만 허용') : t('허용'), disabled: true, on: { click: () => answer(true) } });
    const scope = h('span', { class: 'approval-scope', text: TD.deviceScope(req.viewOnly) });
    remember?.addEventListener('change', () => {
      allowBtn.textContent = remember.checked ? t('24시간 허용') : t('이번 한 번만 허용');
    });
    setTimeout(() => { if (allowBtn.isConnected) allowBtn.disabled = false; }, 1500);
    const d = TD.dialog({
      class: 'approval', size: 'sm', role: 'alertdialog', noBackdropClose: true,
      title: t('원격 연결 요청'), closeLabel: t('거부하고 닫기'), closeTip: t('거부 · Esc'),
      body: h('div', { class: 'dlg-b' }, [
        h('p', { class: 'lede', text: req.viewOnly ? t('같은 테일넷의 PC가 화면 보기를 요청했습니다. 제어하려면 새 승인이 필요합니다.')
          : remember ? t('같은 테일넷의 PC가 이 PC에 연결하려고 합니다.') : t('같은 테일넷의 PC가 이 PC 화면을 보거나 제어하려고 합니다. 허용은 이번 1회만 적용됩니다.') }),
        kv(t('요청 PC'), who !== TD.safeDisplay(req.peerName) ? who + ' · ' + TD.safeDisplay(req.peerName) : TD.safeDisplay(req.peerName)), kv('Tailscale IP', req.peerIp, true), kv(t('남은 시간'), cd),
        remember || req.viewOnly ? kv(t('허용 범위'), scope) : null,
        remember
          ? rememberCheck(remember, t('24시간 인증 유지 허용'), t('상대도 선택하면 {scope} 권한으로 다시 인증 없이 연결할 수 있습니다.', { scope: TD.deviceScope(req.viewOnly) }))
          : h('p', { class: 'note remember-hint', text: S.app?.deviceAccess?.host?.enabled === false
            ? t('24시간 인증 유지는 설정 › 호스트 보안에서 허용할 수 있습니다.')
            : t('이 요청에는 24시간 인증 유지를 사용할 수 없습니다.') }),
        h('p', { class: 'guard', text: t('잘못 누르지 않도록 [허용]은 1.5초 뒤에 눌립니다.') }),
      ]),
      foot: h('div', { class: 'dlg-f' }, [
        h('button', { class: 'btn dlg ghost', type: 'button', text: t('거부'), attrs: { 'data-autofocus': '' }, on: { click: () => answer(false) } }),
        allowBtn,
      ]),
      onClose: (why) => {
        clearInterval(timer);
        S.approvalOpen = null; S.approvalReq = null;
        S.answered.add(req.requestId);
        if (!answered && why !== 'timeout' && why !== 'gone') { answered = true; ipc.respondApproval(req.requestId, false).catch(() => {}); TD.toast(t('{name} 연결 거부', { name: who })); }
        setTimeout(nextApproval, 150);
      },
    });
    S.approvalOpen = d; S.approvalReq = req;
    const timer = setInterval(() => {
      const l = left();
      cd.textContent = mmss(l);
      if (l <= 0) { clearInterval(timer); answered = true; d.close('timeout'); TD.toast(t('응답 시간 초과 · 자동 거부'), 'warn'); }
    }, 500);
  }

  /* ---------- 받는 파일 칩: 글래스 알약 · 완료 8초 뒤 자동 제거 · 3개 초과 시 완료부터 정리 ---------- */
  const RX = new Map(); // transferId → { el, kind, at, t }
  const RX_DISMISSED = new Set();
  const RX_DISMISSED_MAX = 64;
  let rxBox = null;
  const fmtSize = (b) => {
    const n = Number.isFinite(b) && b > 0 ? b : 0;
    return n >= 1073741824 ? (n / 1073741824).toFixed(1) + ' GB'
      : n >= 1048576 ? Math.round(n / 1048576) + ' MB'
        : n >= 1024 ? Math.max(1, Math.round(n / 1024)) + ' KB'
          : Math.round(n) + ' B';
  };
  const rxKind = (st) => (st === 'done' || st === 'completed' ? 'done' : st === 'failed' ? 'failed' : st === 'cancelled' ? 'cancelled' : 'active');
  function markRxDismissed(id) {
    if (RX_DISMISSED.has(id)) RX_DISMISSED.delete(id);
    RX_DISMISSED.add(id);
    while (RX_DISMISSED.size > RX_DISMISSED_MAX) RX_DISMISSED.delete(RX_DISMISSED.values().next().value);
  }
  function dropRx(id) {
    const rec = RX.get(id);
    if (!rec) return;
    clearTimeout(rec.t);
    rec.t = 0;
    RX.delete(id);
    markRxDismissed(id);
    rec.el.remove();
  }
  function evictRx() {
    if (RX.size <= 3) return;
    const shown = Array.from(RX.entries());
    const order = ['done', 'cancelled', 'failed', 'active'];
    shown.sort((a, b) => order.indexOf(a[1].kind) - order.indexOf(b[1].kind) || a[1].at - b[1].at);
    for (const [id] of shown.slice(0, shown.length - 3)) dropRx(id);
  }
  function upsertRx(p) {
    if (p?.isHost !== true || p.direction !== 'receive' || !p.transferId || RX_DISMISSED.has(p.transferId)) return;
    if (typeof p.fileName !== 'string' || !p.fileName.trim()) return;
    const kind = rxKind(p.state);
    let rec = RX.get(p.transferId);
    if (rec && rec.kind !== 'active') return;
    if (kind === 'failed') {
      // A retry has a new transfer id. Keep only the latest failure for this file.
      for (const [id, prev] of RX) {
        if (prev.kind === 'failed' && prev.session === p.sessionId && prev.name === p.fileName && prev.error === p.error) dropRx(id);
      }
    }
    if (!rxBox || !rxBox.isConnected) { rxBox = h('div', { class: 'rxchips', attrs: { 'aria-live': 'polite', 'aria-label': t('받는 파일') } }); document.body.append(rxBox); }
    if (!rec) {
      rec = { el: h('div', { class: 'rxchip' }), at: Date.now(), t: 0 };
      RX.set(p.transferId, rec);
      rxBox.prepend(rec.el);
    }
    const pct = p.totalBytes ? Math.min(100, Math.floor((p.bytesSent / p.totalBytes) * 100)) : 0;
    const meta = () => `${pct}% · ${p.bytesPerSec ? fmtSize(p.bytesPerSec) + '/s' : p.state === 'hashing' ? t('확인 중') : p.state === 'queued' ? t('대기') : '…'}`;
    // 진행 틱은 글자 · 막대만 제자리 갱신 → [취소] 누르는 도중 버튼이 바뀌지 않음
    if (rec.kind === 'active' && kind === 'active') {
      rec.el.querySelector('.rx-meta').textContent = meta();
      const bar = rec.el.querySelector('.fbar');
      bar.value = pct;
      bar.setAttribute('aria-label', `${TD.safeDisplay(p.fileName)} ${pct}%`);
      return;
    }
    clearTimeout(rec.t);
    rec.t = 0;
    rec.kind = kind;
    const x = TD.ib('close', t('닫기'), () => dropRx(p.transferId), { tip: t('닫기') });
    const name = (nm) => h('span', { class: 'rx-name ell', text: nm, attrs: { 'data-tip': `${nm} · ${fmtSize(p.totalBytes)}` } });
    let kids;
    if (kind === 'active') {
      kids = [TD.icon('download', true), name(p.fileName), h('span', { class: 'rx-meta', text: meta() }),
        h('button', { class: 'btn ghost sm', type: 'button', text: t('취소'), attrs: { 'aria-label': t('{file} 받기 취소', { file: p.fileName }) }, on: { click: () => ipc.cancelFileTransfer(p.transferId).catch((e) => TD.toast(ipc.errText(e), 'err')) } }),
        h('progress', { class: 'fbar', attrs: { max: '100', value: String(pct), 'aria-label': `${p.fileName} ${pct}%` } })];
    } else if (kind === 'done') {
      kids = [TD.icon('check', true), name(p.savedName || p.fileName), h('span', { class: 'rx-meta', text: t('받음') }),
        h('button', { class: 'btn ghost sm', type: 'button', text: t('폴더 열기'), on: { click: () => ipc.openTransferFolder(p.transferId).catch((e) => TD.toast(t('폴더를 열 수 없습니다') + ' · ' + ipc.errText(e), 'err', { key: 'rx-open', action: { label: t('받은 파일 폴더'), run: () => ipc.openDownloadsFolder().catch((e2) => TD.toast(ipc.errText(e2), 'err')) } })) } }), x];
      rec.t = setTimeout(() => dropRx(p.transferId), 8000);
    } else {
      if (kind === 'failed') Object.assign(rec, { session: p.sessionId, name: p.fileName, error: p.error });
      kids = [TD.icon('warn', true), name(p.fileName), h('span', { class: 'rx-meta', text: kind === 'failed' ? t('실패') + (p.error ? ' · ' + ipc.errText(p.error, '파일 전송이 중단되었습니다 · 다시 시도하세요') : '') : t('취소됨') }), x];
      rec.t = setTimeout(() => dropRx(p.transferId), 8000);
    }
    rec.el.className = 'rxchip ' + kind;
    rec.el.replaceChildren(...kids);
    evictRx();
  }

  /* ---------- TOFU 지문 불일치 시트 ---------- */
  function fpGroups(fp) {
    const hex = String(fp || '').replace(/[^0-9a-fA-F]/g, '').toUpperCase();
    const out = [];
    for (let i = 0; i < hex.length; i += 4) out.push(hex.slice(i, i + 4));
    return out;
  }
  function fpBlock(label, fp, other, tone) {
    const a = fpGroups(fp), b = fpGroups(other);
    return h('div', { class: 'fp ' + tone }, [
      h('span', { class: 'fp-lbl', text: label }),
      h('code', { class: 'fp-hex', attrs: { 'aria-label': label + ' ' + a.join(' ') } }, a.map((g, i) => h('span', { class: g !== b[i] ? 'diff' : '', text: g }))),
    ]);
  }
  function showTofu(m) {
    if (!m || !m.peerId) return;
    if (S.tofuOpen) S.tofuOpen.close('replace');
    const r = row(m.peerId);
    Object.assign(r, { phase: 'failed', stage: null, error: t('인증서 지문 불일치 · 확인 필요') });
    renderList();
    const trustBtn = h('button', { class: 'btn dlg danger', type: 'button', text: t('새 지문 신뢰'), disabled: true, on: { click: async () => {
      trustBtn.disabled = true;
      try {
        await ipc.trustPeerFingerprint(m.peerId, m.actualFingerprint);
        d.close('trust');
        r.error = t('새 지문 신뢰됨 · 다시 연결하세요');
        renderList();
        TD.toast(t('{name} 새 지문을 신뢰합니다 · 다시 연결하세요', { name: m.peerName }), 'ok');
      } catch (e) { trustBtn.disabled = false; err.textContent = ipc.errText(e); }
    } } });
    setTimeout(() => { if (trustBtn.isConnected) trustBtn.disabled = false; }, 1500); // 오클릭 방지 1.5초
    const err = h('div', { class: 'err-msg', attrs: { 'aria-live': 'polite' } });
    const d = TD.dialog({
      class: 'tofu', size: 'md', role: 'alertdialog', noBackdropClose: true,
      title: t('인증서 지문이 바뀌었습니다'), closeLabel: t('취소'), closeTip: t('취소 · Esc'), closeReason: 'cancel',
      body: h('div', { class: 'dlg-b' }, [
        h('div', { class: 'tofu-pc' }, [TD.icon('warn'), h('strong', { class: 'ell', text: m.peerName || m.peerId }), h('span', { class: 'mono muted', text: m.peerIp || '' })]),
        h('p', { class: 'lede', text: t('처음 연결할 때 저장한 지문과 다릅니다. 상대 PC에서 TailnetDesk를 다시 설치하거나 인증서를 새로 만들지 않았다면 연결하지 마세요.') }),
        h('div', { class: 'fp-grid' }, [fpBlock(t('저장된 지문'), m.expectedFingerprint, m.actualFingerprint, 'old'), fpBlock(t('새 지문 · 달라진 부분 밑줄'), m.actualFingerprint, m.expectedFingerprint, 'new')]),
        h('p', { class: 'guard', text: t('상대 PC의 설정 › 호스트 보안 › 호스트 지문과 직접 비교하세요. [새 지문 신뢰]는 1.5초 뒤에 눌립니다.') }),
        err,
      ]),
      foot: h('div', { class: 'dlg-f' }, [h('button', { class: 'btn dlg ghost', type: 'button', text: t('취소'), attrs: { 'data-autofocus': '' }, on: { click: () => d.close('cancel') } }), trustBtn]),
      onClose: () => { S.tofuOpen = null; },
    });
    S.tofuOpen = d;
  }

  /* ---------- 팔레트 ---------- */
  function paletteItems(q) {
    const qq = q.trim().toLowerCase();
    // 숨긴 PC 는 검색어를 넣었을 때만 (보이는 PC 뒤에 · "숨김" 표시)
    const ids = hiddenIds();
    const pcs = S.peers.filter((p) => (qq ? hay(p).includes(qq) : !isHidden(p, ids)))
      .sort((a, b) => (isHidden(a, ids) - isHidden(b, ids)) || (b.online - a.online))
      .map((p) => ({ label: nameOf(p), sub: (isHidden(p, ids) ? t('숨김') + ' · ' : '') + (aliasOf(p.peerId) ? p.hostName + ' · ' : '') + p.tailscaleIp + ' · ' + (p.dnsName || p.os), dot: !p.online ? '' : p.screenLocked ? 'warn' : p.connectionKind === 'derp' ? 'vio' : 'ok', badge: pathEl(p), run: (shift) => (p.online ? begin(p, shift) : TD.toast(t('{name} 오프라인', { name: nameOf(p) }), 'warn')) }));
    const cmds = [
      { label: t('설정 · 호스트 보안'), sub: t('원격 허용 · 24시간 인증 유지 · 무인 PIN · 방화벽'), run: () => TD.settings.open('host') },
      { label: t('설정 · 시스템 · VDD'), sub: t('TailnetDeskSvc · Ctrl+Alt+Del 정책 · 가상 모니터'), run: () => TD.settings.open('system') },
      { label: t('설정 · 화면 · 언어'), sub: t('테마 · 언어 · 기본 화질 · 클립보드 · 트레이'), run: () => TD.settings.open('display') },
      { label: t('설정 · 정보'), sub: t('버전 · GPL-3.0 · 소스 코드'), run: () => TD.settings.open('about') },
      { label: t('도움말'), sub: t('상태 아이콘 · 연결 방식 · 단축키'), run: () => TD.guide.openSheet() },
      { label: t('목록 새로고침'), sub: 'tailscale status', run: () => retry() },
    ];
    const offline = offlineVisible().length;
    if (offline) cmds.push({ label: t('오프라인 PC 일괄 숨기기 ({n}대)', { n: offline }), sub: t('오프라인인 PC를 목록에서 한 번에 숨깁니다 · 목록 아래에서 다시 표시할 수 있습니다'), run: () => hideOffline() });
    const hs = hostSession();
    if (hs) {
      const who = nameById(hs.peerId, hs.peerName);
      cmds.unshift(
        { label: hs.privacyPaused ? t('내 화면 다시 보이기') : t('내 화면 가리기'), sub: t('내 PC에 연결 중') + ' · ' + who, run: () => toggleHostPrivacy() },
        { label: t('내 PC 연결 끊기'), sub: t('내 PC에 연결 중') + ' · ' + who, run: () => disconnectHost() },
      );
    }
    if (!ipc.isTauri && TD.mock) {
      cmds.push({ label: t('미리보기 · 내 PC 연결 시뮬레이션'), sub: 'tailnet://session-state (isHost)', run: () => TD.mock.simulateHost() });
      cmds.push({ label: t('미리보기 · 수신 요청 시뮬레이션'), sub: 'tailnet://approval-requested', run: () => TD.mock.simulateApproval() });
      cmds.push({ label: t('미리보기 · 지문 불일치 시뮬레이션'), sub: 'tailnet://tofu-mismatch', run: () => TD.mock.simulateTofu() });
      cmds.push({ label: t('미리보기 · 파일 받기 시뮬레이션'), sub: 'tailnet://file-progress (receive)', run: () => TD.mock.simulateReceive() });
      cmds.push({ label: t('미리보기 · 원격 허용 중단 시뮬레이션'), sub: 'tailnet://host-state-changed', run: () => TD.mock.simulateHostStop() });
    }
    const fc = cmds.filter((c) => !qq || (c.label + ' ' + c.sub).toLowerCase().includes(qq));
    return [{ name: 'PC', items: pcs, limit: 30 }, { name: t('명령'), items: fc }];
  }

  /* ---------- 프레임리스 창 버튼 (Tauri 창에서만 · 브라우저 미리보기는 CSS 로 숨김) ---------- */
  let maxOn = false;
  function labelMax() { $('#win-max').setAttribute('aria-label', maxOn ? t('이전 크기로') : t('최대화')); }
  function initWindowControls() {
    labelMax();
    if (!ipc.isTauri) return;
    const max = $('#win-max');
    const fail = () => TD.toast(t('창 제어를 완료하지 못했습니다'), 'err');
    let rev = 0;
    async function sync() {
      const n = ++rev;
      const on = await ipc.win.isMaximized();
      if (n !== rev) return;
      maxOn = on;
      max.classList.toggle('is-max', on);
      labelMax();
    }
    $('#win-min').addEventListener('click', () => ipc.win.minimize().catch(fail));
    max.addEventListener('click', () => ipc.win.toggleMaximize().then(sync).catch(fail));
    $('#win-close').addEventListener('click', () => ipc.win.close().catch(fail));
    ipc.win.onResized(() => { sync().catch(() => {}); }).then(() => sync()).catch(() => {});
  }

  /* ---------- 뷰어의 [다시 연결] (connect_peer 는 런처 전용 → localStorage 로 넘겨받음) ---------- */
  function takeReconnect(raw) {
    let m = null;
    try { m = TD.parseJSON(raw || 'null'); } catch (e) { return; }
    if (!m || !m.peerId || Date.now() - (m.at || 0) > 15000) return;
    try { localStorage.removeItem(RECONNECT_KEY); } catch (e) { /* 무시 */ }
    const p = S.peers.find((x) => x.peerId === m.peerId);
    if (!p) return;
    ipc.win.focus().catch(() => {});
    const r = row(p.peerId);
    if (r.phase === 'live' && r.sessionId && r.sessionId !== m.sessionId) { openViewer(r.sessionId); return; }
    if (r.phase === 'live') { r.phase = 'idle'; r.sessionId = null; r.openIds = []; renderList(); }
    while (TD.dialogOpen()) TD.closeTopDialog();
    begin(p, !!m.viewOnly);
  }
  window.addEventListener('storage', (e) => { if (e.key === RECONNECT_KEY && e.newValue) takeReconnect(e.newValue); });

  /* ---------- 바인딩 ---------- */
  const q = $('#q');
  const syncFind = () => q.parentElement.classList.toggle('has-q', !!S.q);
  q.addEventListener('input', (e) => { S.q = e.target.value; syncFind(); renderList(); });
  q.addEventListener('keydown', (e) => { if (e.key === 'Escape' && e.target.value) { e.preventDefault(); e.stopPropagation(); e.target.value = ''; S.q = ''; syncFind(); renderList(); } });
  $('#refresh').addEventListener('click', () => refresh(false));
  $('#empty-refresh').addEventListener('click', () => { if (S.peers.length) { S.q = ''; q.value = ''; syncFind(); renderList(); q.focus(); } else retry(); });
  $('#hidden-toggle').addEventListener('click', () => toggleHidden());
  $('#hidden-restore-all').addEventListener('click', () => showAllHidden());
  $('#settings-btn').addEventListener('click', () => TD.settings.open());
  $('#help-btn').addEventListener('click', () => TD.guide.openSheet());
  document.addEventListener('keydown', (e) => {
    const typing = document.activeElement && /^(INPUT|TEXTAREA)$/.test(document.activeElement.tagName);
    if ((e.ctrlKey || e.metaKey) && (e.key === 'k' || e.key === 'K')) { e.preventDefault(); if (!TD.dialogOpen()) TD.palette.open(paletteItems); }
    else if ((e.ctrlKey || e.metaKey) && e.key === ',') { e.preventDefault(); if (!TD.dialogOpen()) TD.settings.open(); }
    else if (e.key === 'F1') { e.preventDefault(); if (!TD.dialogOpen() || document.querySelector('.guide-sheet')) TD.guide.openSheet(); }
    else if (e.key === '/' && !TD.dialogOpen() && !typing) { e.preventDefault(); q.focus(); }
    else if (e.key === 'Escape' && !TD.dialogOpen() && !e.defaultPrevented) { if (cancelLatest()) e.preventDefault(); }
  });
  TD.settings.init({ getApp: () => S.app, needsAuthentication, onChange: () => { renderSelf(); renderNotice(); renderList(); } });
  initWindowControls();
  TD.i18n.onChange(() => { renderAll(); labelMax(); if (rxBox) rxBox.setAttribute('aria-label', t('받는 파일')); });

  /* 이벤트 구독을 모두 마친 뒤 load() — 웹뷰 재로드 때 등록 공백 0 */
  const subs = [];
  const on = (ev, fn) => subs.push(ipc.listen(ev, fn).catch(() => null));
  on(ipc.EVENTS.peersUpdated, (tn) => { ++refreshSeq; S.notice = null; applyTailnet(tn); });
  on(ipc.EVENTS.approvalRequested, queueApproval);
  on(ipc.EVENTS.connectStage, onStage);
  on(ipc.EVENTS.hostStateChanged, (hc) => {
    if (!hc || !S.app) return;
    const was = S.app.host && S.app.host.enabled;
    S.app.host = hc;
    showRecovery(hc);
    refreshDeviceAccess();
    renderSelf(); TD.settings.render();
    if (was && !hc.enabled) TD.toast(t('원격 허용이 꺼졌습니다 · 설정 › 호스트 보안에서 다시 켜세요'), 'warn', { key: 'host-stop', action: { label: t('설정'), run: () => TD.settings.open('host') } });
  });
  on(ipc.EVENTS.uiPreferencesChanged, (p) => { if (p) { applyPrefs(p, true); TD.settings.render(); renderHostLive(); renderList(); } });
  on(ipc.EVENTS.sessionState, (info) => {
    if (!info) return;
    // 나를 제어 중인 PC(수신 세션) — 발신 행과 무관. isHost 가 없는 구버전 백엔드는 알려진 세션 ID 로만 구분
    if (info.isHost === true || (info.isHost == null && isHostSession(info))) { adoptHostSession(info, !HL.busy.has('disconnect')); return; }
    const r = row(info.peerId);
    if (info.state === 'connected' || info.state === 'reconnecting') {
      if (r.phase !== 'connecting' && r.phase !== 'live' && r.cancelledAt) return;
      if (r.phase !== 'connecting' && r.sessionId !== info.sessionId) { syncSessions(); return; }
      if (r.phase === 'connecting') { r.sessionId = info.sessionId; return; } // 연결 흐름이 '화면 여는 중' 뒤 live 로 전환
      markLive(info);
    } else if (r.sessionId === info.sessionId && r.phase === 'live') { r.phase = 'idle'; r.sessionId = null; r.openIds = []; TD.toast(t('{name} 연결 종료', { name: nameById(info.peerId, info.peerName) })); }
    renderList();
  });
  on(ipc.EVENTS.serviceAlert, (a) => { if (a && a.message) TD.toast(ipc.errText(a.message), a.level === 'error' ? 'err' : 'warn'); });
  on(ipc.EVENTS.activeMonitors, (p) => {
    if (!p || !Array.isArray(p.monitorIds)) return;
    const r = Array.from(S.rows.values()).find((x) => x.sessionId === p.sessionId);
    if (!r) return;
    r.openIds = p.monitorIds.slice();
    renderList();
  });
  on(ipc.EVENTS.tofuMismatch, showTofu);
  on(ipc.EVENTS.fileProgress, upsertRx);
  // 창 포커스 · 표시 복귀(트레이에서 돌아옴) → 가벼운 로컬 승인 스냅숏으로 재동기화
  window.addEventListener('focus', resyncApprovals);
  document.addEventListener('visibilitychange', () => { if (!document.hidden) resyncApprovals(); });
  const refreshTimer = setInterval(() => { if (!document.hidden && !S.notice && S.loaded && !rowMenu) refresh(true); }, 15000);
  window.addEventListener('pagehide', () => {
    clearInterval(refreshTimer);
    if (busyTimer) { clearInterval(busyTimer); busyTimer = 0; }
  });
  ipc.detectH264();
  Promise.all(subs).then(load);
  /* QA 진단용 읽기 전용 상태 */
  TD.launcherState = () => ({ rows: Array.from(S.rows.entries()).map(([id, r]) => ({ id, phase: r.phase, stage: r.stage, sessionId: r.sessionId || null, error: r.error || null })), approvals: S.approvals.map((a) => a.requestId), approvalOpen: S.approvalReq ? S.approvalReq.requestId : null, rxActive: RX.size, rxDismissed: RX_DISMISSED.size, hostSession: hostSession() ? Object.assign({}, hostSession()) : null, hidden: { ids: hiddenIds().slice(), open: S.hiddenOpen } });
})();

/* 메인 런처 v0.4.0 — 40px 프레임리스 타이틀바 + 44px 행 목록 + 글래스 시트.
 * 첫 페인트는 정적 HTML(머리행 · 스켈레톤 6행) → 이벤트 구독 완료 → load() → body.is-loading 해제.
 * 연결 대기: 행 배경 --sel-bg + 14px 링 + 실제 단계 문구(tailnet://connect-stage: 연결 중 → 보안 지문 확인 중 → 인증 중
 *            → 승인 대기 · 0:27 / PIN 확인 중 → 화면 여는 중) + 승인 축소 막대 + [취소](Esc = cancel_connect).
 * v0.4: #filters 제거(검색 중심) · PC 별칭(peerAliases: 목록 · 검색 · 팔레트 · 대화상자 · 토스트 · 뷰어 제목) ·
 *       승인 재동기화(get_pending_approvals · 창 복귀) · respond_approval=false 는 만료 안내 · host-state-changed 즉시 반영 ·
 *       지문 불일치는 [td:tofu.mismatch] 만 · 창을 하나도 못 열면 live 로 표시하지 않고 세션을 정리.
 * v1.1: 수신 세션(SessionInfoDto.isHost) = "내 PC에 연결 중" 라이브 띠(#host-live: 공유 일시 중지 · 연결 끊기) + 상태 열 배지.
 *       PC 숨기기(hiddenPeerIds): 행 우클릭 [목록에서 숨기기] · [오프라인 PC 일괄 숨기기](팔레트에도) + [실행 취소] 토스트 ·
 *       목록 아래 조용한 #hidden-bar(숨긴 PC 가 없으면 숨김 → 화면 변화 0) · 펼치면 흐린 행 + [다시 표시].
 * PC별 접근 제어: 발신 [연결 잠금](lockedPeerIds) × 수신 정책(deviceAccess.host.peerRules: 신뢰 · 항상 승인 · 수신 차단) — 행 우클릭으로 켜고 끔 ·
 *       이름 옆 표시(오프라인 · 숨긴 PC 에도 유지) · 잠긴 PC 로의 연결은 모든 경로가 거치는 begin() 한 곳에서 막음. */
(function () {
  'use strict';
  const TD = window.TD;
  const { $, h } = TD;
  const t = TD.t;
  const ipc = TD.ipc;
  const PRESETS = [
    { value: 'primary', label: '기본', tip: '주 모니터 1개를 창 하나로' },
    { value: 'split', label: '분할 보기', tip: '모니터 최대 4개를 창 하나에 나란히' },
    { value: 'allWindows', label: '모니터별 창', tip: '모니터를 최대 4대까지 각각 새 창으로 엽니다' },
    { value: 'last', label: '마지막', tip: '이 PC에서 마지막으로 쓴 배치' },
  ];
  const LAST_LAYOUT_KEY = TD.layout.LAST_KEY;
  const RECONNECT_KEY = 'td.reconnect';
  const MAX_VIEWER_PCS = 4; // 다중 PC 동시 발신 최대 4대
  const APPROVAL_MS = 30000;
  const S = { app: null, peers: [], q: '', rows: new Map(), approvals: [], approvalOpen: null, approvalReq: null, answered: new Set(), notice: null, tofuOpen: null, loaded: false, hiddenOpen: false, checkedAt: 0, listOf: null };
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
  // Older services do not include a scope. A known scope must agree with the displayed tailnet.
  function peerRules(app) {
    const rules = app?.deviceAccess?.host?.peerRules || [];
    const network = app?.tailnet?.tailnetName;
    return rules.some((rule) => rule.network && rule.network !== network)
      ? rules.filter((rule) => !rule.network || rule.network === network) : rules;
  }
  let renderIndex = null;
  function buildRenderIndex(now) {
    const rulesByPeer = new Map();
    for (const rule of peerRules(S.app)) {
      if (rule && rule.peerId) rulesByPeer.set(rule.peerId, rule);
    }
    const lockedSet = new Set(Array.isArray(prefs().lockedPeerIds) ? prefs().lockedPeerIds : []);
    const hiddenSet = new Set(hiddenIds());
    const rememberedByPeer = new Map();
    for (const item of (S.app?.deviceAccess?.remembered || [])) {
      if (item && item.peerId && item.expiresAtUnix * 1000 > now && !rememberedByPeer.has(item.peerId)) {
        rememberedByPeer.set(item.peerId, item);
      }
    }
    return { rulesByPeer, lockedSet, hiddenSet, rememberedByPeer };
  }
  const isHidden = (p, ids) => (ids instanceof Set ? ids.has(p.peerId) : ids ? ids.includes(p.peerId) : renderIndex ? renderIndex.hiddenSet.has(p.peerId) : hiddenIds().includes(p.peerId)) && !peerBusy(p);
  const currentFilter = () => (TD.launcherFilters ? TD.launcherFilters.normalizeFilter(prefs().launcherFilter) : { tier: 'all', onlineOnly: false, excludeLocked: false, viewOnlyOnly: false });
  const KEY_WARN_SECS = 14 * 86400;
  const dismissedKeyExpiries = () => (prefs().dismissedKeyExpiries && typeof prefs().dismissedKeyExpiries === 'object' ? prefs().dismissedKeyExpiries : {});
  function keyExpiryState(p) {
    if (!p) return null;
    if (p.keyExpired === true) return { kind: 'expired' };
    if (Number.isFinite(p.keyExpiresInSecs) && p.keyExpiresInSecs <= KEY_WARN_SECS && p.keyExpiresInSecs >= 0) {
      const expiryUnix = Number.isFinite(p.keyExpiryUnix) ? p.keyExpiryUnix : null;
      if (expiryUnix != null && dismissedKeyExpiries()[p.peerId] === expiryUnix) return null;
      return { kind: 'soon', days: Math.max(1, Math.ceil(p.keyExpiresInSecs / 86400)), expiryUnix };
    }
    return null;
  }
  const keyExpiryText = (key) => (key.kind === 'expired' ? t('Tailscale 로그인 만료됨') : t('Tailscale 로그인 {days}일 후 만료', { days: key.days }));
  /* 자리가 좁으면 짧은 글자, 더 좁으면 아이콘만 (launcher.css) · 전체 뜻은 풍선 도움말에 */
  const keyChipParts = (key) => [TD.icon('key', true), h('span', { class: 'kc-full', text: keyExpiryText(key) }),
    h('span', { class: 'kc-short', attrs: { 'aria-hidden': 'true' }, text: key.kind === 'expired' ? t('만료됨') : t('{days}일 후 만료', { days: key.days }) })];
  /* 바뀐 항목만 설정 창과 같은 저장 줄에 넣음 — 실패하면 그 항목만 저장된 값으로 돌아간 뒤 onError */
  const savePrefs = (patch, key, onError) => TD.settings.savePrefs(S.app, patch, key, onError);
  function dismissKeyExpiry(p, expiryUnix) {
    if (!p || !S.app || !Number.isFinite(expiryUnix)) return;
    const map = Object.assign({}, dismissedKeyExpiries(), { [p.peerId]: expiryUnix });
    savePrefs({ dismissedKeyExpiries: map }, 'key-expiry', (e) => {
      renderList();
      TD.toast(ipc.errText(e), 'err', { key: 'key-expiry' });
    });
    renderList();
  }

  /* ---------- PC별 접근 제어: 발신 연결 잠금 × 수신 정책 × 보기 전용 Cap ---------- */
  const isLocked = (peerId) => (renderIndex ? renderIndex.lockedSet.has(peerId) : (Array.isArray(prefs().lockedPeerIds) && prefs().lockedPeerIds.includes(peerId)));
  const ruleFor = (id) => renderIndex ? renderIndex.rulesByPeer.get(id) : peerRules(S.app).find((rule) => rule.peerId === id);
  const inboundOf = (peerId) => {
    const rule = ruleFor(peerId);
    return rule && ['trusted', 'alwaysApprove', 'blocked'].includes(rule.policy) ? rule.policy : 'default';
  };
  const isViewOnlyPeer = (peerId) => !!ruleFor(peerId)?.viewOnlyOnly;
  const hostGrantsFor = (p) => {
    const list = S.app?.deviceAccess?.host?.devices;
    if (!Array.isArray(list)) return [];
    const now = Date.now();
    return list.filter((item) => item.expiresAtUnix * 1000 > now
      && (item.peerId
        ? item.peerId === p.peerId
        : !!(item.peerIp && p.tailscaleIp && item.peerIp === p.tailscaleIp)));
  };
  const lockedToast = (p) => TD.toast(t(TD.i18n.CODES['peer.outboundLocked']), 'warn', { key: 'peer-locked:' + p.peerId });
  /* 정책 배지 [톤, 아이콘, 글자, 풀이] — 걸린 규칙이 없으면 null */
  function accessBadge(p) {
    const locked = isLocked(p.peerId), inbound = inboundOf(p.peerId);
    const tips = [
      inbound === 'blocked' ? t('수신 차단') + ' · ' + t('내 PC로 들어오는 연결을 모두 거절합니다') : null,
      inbound === 'alwaysApprove' ? t('항상 승인') + ' · ' + (S.app?.deviceAccess?.host?.defaultInboundPolicy === 'allowlistOnly'
        ? t('선택 기기만 허용 중이라 차단됩니다') : t('내 PC에 접속할 때마다 승인이 필요합니다')) : null,
      inbound === 'trusted' ? t('신뢰') + ' · ' + t('기본 수신 정책만 예외로 합니다. 태그와 인증 조건은 그대로입니다') : null,
      isViewOnlyPeer(p.peerId) ? t('보기 전용') + ' · ' + t('이 PC에서 들어오는 연결을 항상 보기 전용으로 제한합니다') : null,
      locked ? t('연결 잠금') + ' · ' + t('내 PC에서 연결하지 못하게 잠갔습니다') : null,
    ].filter(Boolean).join('\n');
    if (inbound === 'blocked') return ['bad', 'ban', locked ? t('차단 · 잠금') : t('수신 차단'), tips];
    if (inbound === 'alwaysApprove') return locked ? ['warn', 'connect-off', t('승인 · 잠금'), tips] : ['vio', 'shield', t('항상 승인'), tips];
    if (inbound === 'trusted') return locked ? ['warn', 'connect-off', t('신뢰 · 잠금'), tips] : ['ok', 'check', t('신뢰'), tips];
    return locked ? ['warn', 'connect-off', t('연결 잠금'), tips] : null;
  }

  /* ---------- 오래된 목록 ----------
   * Tailscale 이 멈췄거나 응답하지 않으면 목록은 마지막으로 확인된 모습일 뿐임 → 온라인처럼 보이지 않고 새 연결도 막음.
   * 켜져 있을 때의 경고(warning)는 목록이 오래됐다는 뜻이 아님 */
  const outdated = () => !!S.app && (!!S.notice || !S.app.tailnet?.running);
  /* 답이 늦어 받은 예전 목록: 연결은 막지 않지만 지금의 모습처럼 보이지도 않음 */
  const looksOld = () => outdated() || !!S.app?.tailnet?.stale;
  const peerTagPolicy = () => S.app?.deviceAccess?.host?.peerTagPolicy;
  const tagLimited = () => TD.peerTags.restricted(peerTagPolicy());
  function checkTagAccess(tn, prior) {
    const access = S.app?.deviceAccess, host = access?.host, policy = host?.peerTagPolicy;
    // A legacy service can only represent an empty registry. Never interpret
    // missing or malformed current data as an instruction to lift a restriction.
    const supported = host?.peerTagPolicySupported;
    if (supported === true) {
      if (TD.peerTags.valid(policy)) return;
    } else if ((supported === false || supported === undefined) && !prior?.network &&
        (policy === undefined || (TD.peerTags.valid(policy) && !policy.network))) return;
    tn.peerTagPolicyUnavailable = true;
    if (access) { access.host = null; access.remembered = []; }
  }
  const currentTagScope = (tn, policy) => tn.running && !tn.stale &&
    tn.tailnetName === policy.network && tn.tagDnsSuffix?.toLowerCase() === policy.dnsSuffix;
  const TAGS_UNCHECKED = '태그를 확인할 때까지 PC 목록을 숨깁니다';
  const TAG_NETWORK_CHANGED = '현재 테일넷을 다시 확인하세요.';
  function tagListMessage() {
    const tn = S.app?.tailnet;
    if (tn?.peerTagPolicyUnavailable) return '태그 제한 설정을 확인할 수 없습니다.';
    if (!tagLimited()) return '';
    if (looksOld() || !tn?.tailnetName || !tn.tagDnsSuffix) return TAGS_UNCHECKED;
    const policy = peerTagPolicy();
    if (tn.tailnetName !== policy.network || tn.tagDnsSuffix.toLowerCase() !== policy.dnsSuffix) return TAG_NETWORK_CHANGED;
    if (S.peers.length) return '';
    return TD.peerTags.effective(policy).tags.length ? '허용 태그와 일치하는 PC가 없습니다' : '일치하는 PC가 없습니다';
  }
  const offerTagSettings = (message) => message === TAG_NETWORK_CHANGED ||
    message === '허용 태그와 일치하는 PC가 없습니다' || message === '일치하는 PC가 없습니다';
  function missingPeer() {
    const message = tagListMessage() || (tagLimited() ? '허용된 Tailscale 태그가 없는 PC입니다.' : '현재 테일넷에서 확인되지 않은 PC입니다');
    TD.toast(t(message), 'warn');
  }
  // A group represents a distinct set of tags. Never add the same PC once per matching tag.
  // Blocked tags always win over allowed tags, including on intersection peers.
  function previewPeerTags(tags, blockedTags = []) {
    const tn = S.app?.tailnet;
    if (!tn?.tailnetName || !tn.tagDnsSuffix || tn.peerTagPolicyUnavailable || looksOld() || !Array.isArray(tn.tagGroups)) return null;
    // With no active rules the list also contains peers whose tags cannot be
    // verified (for example an expired offline device). They are not tag groups.
    if (!tags.length && !blockedTags.length) return tn.peers.length;
    const active = { tags, blockedTags };
    let matches = tags.length ? 0 : (tn.untaggedPeerCount || 0);
    for (const group of tn.tagGroups) if (TD.peerTags.matches(active, group.tags)) matches += group.count;
    return matches;
  }
  function peerStillListed(peer) {
    if (!S.app?.tailnet?.peerTagPolicyUnavailable && (!tagLimited() ||
        S.peers.some((p) => p.peerId === peer.peerId && p.tailscaleIp === peer.tailscaleIp))) return true;
    missingPeer();
    return false;
  }
  function checkedText() {
    if (!S.checkedAt) return t('확인 안 됨');
    const n = Math.max(1, Math.floor((Date.now() - S.checkedAt) / 60000));
    return n < 60 ? t('{n}분 전 확인', { n }) : t('{n}시간 전 확인', { n: Math.floor(n / 60) });
  }
  const OUTDATED_HINT = 'Tailscale이 꺼져 있거나 응답하지 않아 연결할 수 없습니다 · Tailscale을 확인한 뒤 [다시 시도]를 누르세요';
  /* 연결할 수 없는 PC. 열린 연결은 늘 쓸 수 있고, 연결 중이거나 목록이 오래됐으면 begin 이 이유를 알림 */
  const unreachable = (p) => !p.online && !outdated() && !['live', 'connecting'].includes(S.rows.get(p.peerId)?.phase);

  /* ---------- 셀 ---------- */
  /* PC 이름 앞의 점: 목록과 검색 창이 함께 씀. 경로(직접 · 중계)의 색은 경로 칸에만 */
  function dotTone(p) {
    const phase = S.rows.get(p.peerId)?.phase;
    return phase === 'live' ? 'ok' : !p.online || looksOld() ? '' : phase === 'failed' ? 'err' : p.screenLocked ? 'warn' : 'ok';
  }
  function pathEl(p) {
    if (looksOld()) return h('span', { class: 'path', attrs: { 'data-tip': t('마지막으로 확인된 목록입니다 · 지금은 다를 수 있습니다') } }, [h('span', { class: 'dot', attrs: { 'aria-hidden': 'true' } }), h('span', { class: 'ell', text: checkedText() })]);
    if (!p.online) return h('span', { class: 'path', attrs: { 'data-tip': t('테일넷에서 오프라인') } }, [h('span', { class: 'dot', attrs: { 'aria-hidden': 'true' } }), t('오프라인')]);
    const kind = p.connectionKind === 'direct' ? t('직접') : p.connectionKind === 'derp' ? t('중계') : t('확인 중');
    const ms = p.latencyMs != null ? ' ' + p.latencyMs + 'ms' : '';
    const hi = p.latencyMs != null && p.latencyMs >= 300;
    const tone = hi ? 'err' : p.connectionKind === 'direct' ? 'ok' : p.connectionKind === 'derp' ? 'vio' : '';
    const tip = hi ? t('지연이 큽니다 · 화면이 늦게 반응할 수 있습니다') : p.connectionKind === 'direct' ? t('두 PC가 직접 연결됩니다') : p.connectionKind === 'derp' ? t('Tailscale 중계 서버를 거쳐 연결됩니다 · 조금 느릴 수 있습니다') : t('경로 확인 중');
    return h('span', { class: 'path' + (hi ? ' hi' : ''), attrs: { 'data-tip': tip } }, [h('span', { class: 'dot ' + tone, attrs: { 'aria-hidden': 'true' } }), h('span', { class: 'ell', text: kind + ms })]);
  }
  const mmss = (ms) => { const s = Math.max(0, Math.ceil(ms / 1000)); return Math.floor(s / 60) + ':' + String(s % 60).padStart(2, '0'); };
  /* §11.2 tailnet://connect-stage → 행 단계 (이벤트가 없는 구버전 백엔드는 "연결 중" 그대로 — 가짜 타이머 없음) */
  const STAGES = { dialing: 'dial', fingerprint: 'fp', handshaking: 'auth', approvalRequired: 'approval', approvalSent: 'approval', pinVerifying: 'pin', rememberVerifying: 'auth', opening: 'open' };
  function stageText(r) {
    if (r.stage === 'approval') return t('승인 대기 · {time}', { time: mmss(r.deadline - performance.now()) });
    if (r.stage === 'fp') return t('보안 지문 확인 중');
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
      const total = Number.isFinite(ev.timeoutSecs) ? Math.max(0, ev.timeoutSecs * 1000) : APPROVAL_MS;
      // Required and sent can describe the same wait. Only a new attempt resets it.
      if (r.deadline == null) r.total = total;
      r.deadline = Math.min(r.deadline ?? Infinity, performance.now() + total);
    }
    r.stage = st;
    // PIN 대신 승인으로 바뀐 이유를 알림 (PIN 은 보내지 않음)
    if (ev.stage === 'approvalRequired') {
      r.viaApproval = true;
      if (keptPin?.peerId === ev.peerId) keptPin.drop(); // it is not sent any more
    }
    if (ev.stage === 'approvalRequired') TD.toast(nameById(ev.peerId) + ' · ' + t('상대 PC가 승인 확인을 요구해 승인 요청을 보냈습니다'), 'info', { key: 'approval-required:' + ev.peerId });
    syncBusyTimer();
    tickBusy();
  }
  /* 이 PC 로 들어온 수신 세션(최대 1개) — 끊긴 세션은 없는 것으로 봄 */
  const hostSession = () => { const hs = S.app && S.app.hostSession; return hs && hs.state !== 'disconnected' ? hs : null; };
  const hostFor = (p) => { const hs = hostSession(); return hs && hs.peerId === p.peerId ? hs : null; };
  /* 서비스가 답하지 않아 연결 상태를 모름. 이때 hostSession 은 마지막으로 확인된 세션일 뿐임 */
  const connectionUnchecked = () => !!S.app?.host?.connectionUnchecked;
  /* What was sent to the host and may have changed whether sharing is paused: a resume, or a disconnect (whoever comes back
   * is not paused). Until the host was read after the answer, "paused" is not certain. So it is not shown, and a pause is on offer. */
  const unsettled = new Set(); // { kind, id: session, after: the last reading that began before the answer }
  function unsettle(kind, id) {
    const mark = { kind, id, after: null };
    unsettled.add(mark);
    renderHostLive(); renderList();
    return () => { mark.after = syncSeq; };
  }
  /* 'paused' only if that is certain; 'resume' or 'disconnect' if it was paused and that is on its way; '' if it is not paused. */
  function pauseOf(hs) {
    if (!hs?.privacyPaused || connectionUnchecked()) return '';
    const open = [...unsettled].filter((mark) => mark.id === hs.sessionId).map((mark) => mark.kind);
    if (open.length) return open.includes('resume') ? 'resume' : 'disconnect';
    // A pause requested while resuming or unchecked needs a newer number.
    return waitingOnOldPause(hs) ? '' : 'paused';
  }
  const doubtfulPause = (kind) => [kind === 'resume' ? t('공유 다시 시작 중') : t('연결 끊는 중'), t('상대에게 내 화면이 보이고 있을 수 있습니다')];
  /* 수신 세션의 한 줄 상태: [톤, 아이콘, 배지 글자, 풀이] — 모름 > 재연결 > 가림 > 보기 전용 > 제어 */
  function hostStatus(hs) {
    if (connectionUnchecked()) return ['warn', 'warn', t('확인할 수 없음'), t('마지막으로 연결되어 있던 PC입니다 · 지금도 연결되어 있는지 확인할 수 없습니다')];
    if (hs.state === 'reconnecting') return ['warn', 'sync', t('재연결 대기'), t('연결이 잠시 끊겨 이 PC가 다시 연결되기를 기다리고 있습니다')];
    const pause = pauseOf(hs);
    if (pause && pause !== 'paused') return ['warn', 'sync', ...doubtfulPause(pause)];
    if (pause) return ['warn', 'eye-off', t('공유 일시 중지됨'), t('이 PC에 내 화면을 보여 주지 않고 입력도 받지 않습니다')];
    if (hs.viewOnly) return ['vio', 'eye', t('내 PC 보는 중'), t('이 PC가 내 PC 화면을 보고 있습니다 (보기 전용)')];
    return ['ok', 'desktop', t('내 PC 제어 중'), t('이 PC가 내 PC를 원격 제어하고 있습니다')];
  }
  const st = (cls, iconName, text, tip) => h('span', { class: 'state ' + cls, attrs: tip ? { 'data-tip': tip } : null }, [iconName ? TD.icon(iconName, true) : null, h('span', { class: 'ell st-t', text })]);
  /* 접근 규칙은 이름 옆의 작은 표시로, 상태 칸은 연결 방법 · 화면 잠김만 → 서로 가리지 않음 */
  function accessChip(p) {
    const access = accessBadge(p);
    if (!access) return null;
    const [tone, iconName, text, tip] = access;
    return h('span', { class: 'acc-chip t-' + tone, attrs: { 'data-tip': tip } }, [TD.icon(iconName, true), h('span', { class: 'acc-t', text })]);
  }
  function stateEl(p, r) {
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
    const remembered = savedFor(p);
    const expired = needsAuthentication(remembered);
    const savedTip = expired ? t(TD.i18n.CODES['auth.rememberExpired']) : remembered ? TD.deviceScope(remembered.viewOnly) + ' · ' + TD.deviceTime(remembered.expiresAtUnix) : '';
    if (!p.online) return st('', null, '');
    if (p.screenLocked) return st('lock', 'lock', t('화면 잠김'), t('잠금 · 로그인 화면') + (p.unattendedReady ? ' · ' + t('무인 PIN 연결 가능') : ''));
    if (expired) return st('key', 'key', t('다시 인증'), savedTip);
    if (remembered) return st('key', 'key', t('인증 유지'), savedTip);
    if (p.unattendedReady) return st('key', 'key', t('무인'), t('무인 PIN으로 바로 연결 가능'));
    return st('', null, '');
  }
  /* 행의 이름(화면 낭독기): PC 이름 뒤에 보이는 것과 같은 순서로 경로 · 상태 · 규칙 · 실패 이유. 바뀔 때마다 달라지는 지연 시간 · 남은 초는 뺌 */
  function spokenRow(p, r, label, tucked) {
    const path = looksOld() ? checkedText() : !p.online ? t('오프라인')
      : p.connectionKind === 'direct' ? t('온라인 · 직접') : p.connectionKind === 'derp' ? t('온라인 · 중계') : t('온라인');
    const state = r.phase === 'connecting' ? t('연결 중') : tucked ? '' : stateEl(p, r).querySelector('.st-t').textContent;
    const access = accessBadge(p), key = keyExpiryState(p);
    return [label + (tucked ? ' · ' + t('숨김') : ''), isPinned(p.peerId) ? t('맨 위에 고정됨') : '', path, state, access && access[2], isViewOnlyPeer(p.peerId) ? t('보기 전용으로 제한') : '',
      key ? keyExpiryText(key) : '', r.phase === 'failed' ? r.error : ''].filter(Boolean).join(', ');
  }
  function rowActions(p, r) {
    if (r.phase === 'live') return [
      { icon: 'window', label: '뷰어 창 열기', aria: '{name} 뷰어 창 열기', run: () => openViewer(r.sessionId), cls: 'accent' },
      { icon: 'disconnect', label: '연결 끊기', aria: '{name} 연결 끊기', run: () => disconnect(p), cls: 'danger' },
    ];
    if (r.phase === 'connecting') return [];
    const stale = outdated(), disabled = unreachable(p), locked = !disabled && isLocked(p.peerId);
    return [
      r.phase === 'failed' && !disabled
        ? { icon: 'retry', label: '다시 연결', aria: '{name} 다시 연결', run: () => begin(p, r.viewOnly), locked, stale }
        : { icon: 'connect', label: '원격 연결', aria: '{name} 원격 연결', run: () => begin(p, false), tip: '원격 연결 · 더블클릭', disabled, locked, stale },
      { icon: 'eye', label: '보기 전용 연결', aria: '{name} 보기 전용 연결', run: () => begin(p, true), disabled, locked, stale },
    ];
  }
  function actButtons(p, r) {
    const name = nameOf(p);
    if (r.phase === 'connecting') return [h('button', { class: 'btn ghost sm', type: 'button', text: t('취소'), data: { fk: p.peerId + ':cancel' }, attrs: { 'aria-label': t('{name} 연결 취소', { name }), 'data-tip': t('연결 취소 · Esc') }, on: { click: () => cancel(p) } })];
    // 잠긴 PC · 오래된 목록의 버튼은 aria-disabled: 툴팁 · 포커스가 살아 있고, 누르면 이유를 토스트로 알림
    return rowActions(p, r).map((a) => {
      const button = TD.ib(a.icon, t(a.aria, { name }), a.run, {
        cls: a.cls, disabled: a.disabled, data: { fk: p.peerId + ':' + a.icon }, attrs: a.locked || a.stale ? { 'aria-disabled': 'true' } : null,
        tip: t(a.disabled ? '오프라인' : a.stale ? OUTDATED_HINT : a.locked ? '연결 잠금 상태 · 우클릭에서 해제' : a.tip || a.label),
      });
      // 주 동작은 글자로도 보임 — 아이콘만으로는 처음 쓰는 사람이 연결 버튼을 찾기 어려움
      if (a.icon === 'connect' || a.icon === 'retry') button.append(h('span', { text: t('연결') }));
      return button;
    });
  }
  function rowPrimary(p) {
    const r = row(p.peerId);
    if (unreachable(p)) return;
    begin(p, r.phase === 'failed' ? !!r.viewOnly : false);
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
    // checked 를 주면 켜고 끄는 항목(menuitemcheckbox) · radio 는 그중 하나만 고름 · sub = 무엇을 막는지 한 줄 설명
    const item = ({ id, icon, label, vars, run, cls, checked, sub, radio }, into = menu) => {
      const check = checked != null;
      const attrs = { role: radio ? 'menuitemradio' : check ? 'menuitemcheckbox' : 'menuitem', tabindex: '-1' };
      if (check) Object.assign(attrs, { 'aria-checked': String(checked), 'aria-label': t(label, vars), 'aria-describedby': id + '-sub' });
      else if (sub && id) Object.assign(attrs, { 'aria-label': t(label, vars), 'aria-describedby': id + '-sub' });
      const classes = [cls, !check && sub ? 'ctx-rich' : ''].filter(Boolean).join(' ') || undefined;
      into.append(h('button', { type: 'button', id, class: classes, attrs,
        on: { click: async () => {
          closeRowMenu();
          try { await run(); } catch (err) { TD.toast(ipc.errText(err), 'err'); }
        } },
      }, [TD.icon(icon, true), ...(check || sub
        ? [h('span', { class: 'ctx-text' }, [h('span', { class: 'ctx-label', text: t(label, vars) }), h('small', { id: id ? id + '-sub' : undefined, text: sub })]), ...(check ? [TD.icon('check', 'sm ctx-check')] : [])]
        : [t(label, vars)])]));
    };
    const actions = rowActions(p, row(p.peerId)).filter((a) => !a.disabled && !a.locked && !a.stale);
    actions.forEach((action) => item(action));
    if (actions.length) separator();
    const alias = aliasOf(p.peerId);
    item({ icon: 'edit', label: alias ? '별칭 바꾸기…' : '별칭 설정…', run: () => aliasSheet(p) });
    if (alias) item({ icon: 'retry', label: '원래 이름 복원', run: () => saveAlias(p, null) });
    separator();
    item({ icon: 'copy', label: 'IP 복사', run: async () => {
      try { await TD.ipc.copyText(p.tailscaleIp); TD.toast(t('IP를 복사했습니다'), 'ok'); }
      catch { TD.toast(t('클립보드에 쓸 수 없습니다'), 'err'); }
    } });
    // 접근 제어: 내 PC → 이 PC(연결 잠금) 와 이 PC → 내 PC(수신 정책 + 보기 전용 Cap)
    const locked = isLocked(p.peerId), inbound = inboundOf(p.peerId), viewOnlyCap = isViewOnlyPeer(p.peerId);
    separator();
    item({ id: 'ctx-lock', icon: 'connect-off', label: '연결 잠금', checked: locked, sub: t('내 PC에서 실수로 연결하지 않게 막습니다'), run: () => setLocked(p, !locked) });
    separator();
    // 수신 규칙은 하나만 고를 수 있음: 평소에는 지금 값만 보이고, 누르면 그 자리에서 펼쳐짐 (좁은 창에서도 옆으로 넘치지 않게)
    const rules = [
      { policy: 'default', id: 'ctx-default', icon: 'settings', label: '기본 설정 사용', sub: t('설정에서 정한 기본 수신 정책을 따릅니다') },
      { policy: 'trusted', id: 'ctx-trust', icon: 'star', label: '신뢰 기기 (허용 목록)', sub: t('기본 수신 정책만 예외로 합니다. 태그와 인증 조건은 그대로입니다') },
      { policy: 'alwaysApprove', id: 'ctx-approve', icon: 'shield', label: '항상 승인 필요', sub: t('PIN이나 24시간 인증 유지 없이 매번 승인 창에서 확인합니다') },
      { policy: 'blocked', id: 'ctx-block', icon: 'ban', label: '원격 받지 않기 (수신 차단)', sub: t('들어오는 접속만 거절합니다 · 목록에는 그대로 보입니다'), cls: 'danger' },
    ];
    const chosen = rules.find((x) => x.policy === inbound) || rules[0];
    const ruleGroup = h('div', { id: 'ctx-rules', class: 'ctx-group', hidden: true, attrs: { role: 'group', 'aria-label': t('수신 규칙') } });
    const ruleButton = h('button', {
      type: 'button', id: 'ctx-rule', class: 'ctx-rich',
      attrs: { role: 'menuitem', tabindex: '-1', 'aria-haspopup': 'menu', 'aria-expanded': 'false', 'aria-controls': 'ctx-rules', 'aria-label': t('수신 규칙'), 'aria-describedby': 'ctx-rule-sub' },
      on: { click: (e) => showRules(ruleGroup.hidden, e.detail > 0) },
    }, [TD.icon('shield', true), h('span', { class: 'ctx-text' }, [h('span', { class: 'ctx-label', text: t('수신 규칙') }), h('small', { id: 'ctx-rule-sub', text: t(chosen.label) })]), h('span', { class: 'ctx-caret', attrs: { 'aria-hidden': 'true' } })]);
    menu.append(ruleButton, ruleGroup);
    for (const x of rules) item({ ...x, radio: true, checked: x === chosen, run: () => (x === chosen ? null : setInbound(p, x.policy)) }, ruleGroup);
    item({ id: 'ctx-viewonly', icon: 'input-off', label: '보기 전용으로 제한', checked: viewOnlyCap, sub: t('이 PC에서 들어오는 연결을 항상 보기 전용으로 제한합니다'), run: () => setViewOnlyPeer(p, !viewOnlyCap) });
    const hostGrants = hostGrantsFor(p);
    if (hostGrants.length) {
      const latest = hostGrants.reduce((a, b) => (b.expiresAtUnix > a.expiresAtUnix ? b : a));
      item({
        id: 'ctx-revoke-grant',
        icon: 'key',
        label: '24시간 인증 유지 철회',
        sub: TD.deviceScope(latest.viewOnly) + ' · ' + TD.deviceTime(latest.expiresAtUnix),
        cls: 'danger',
        run: () => revokeHostGrants(p, hostGrants),
      });
    }
    // 숨기기: 숨김 목록에 있는 PC 는 [목록에 다시 표시], 그 외에는 연결 중이 아닐 때만 [목록에서 숨기기]
    const listed = hiddenIds().includes(p.peerId), pinned = isPinned(p.peerId);
    separator();
    if (!listed) item({ id: 'ctx-pin', icon: 'pin', label: pinned ? '고정 해제' : '목록 맨 위에 고정', run: () => setPinned(p, !pinned) });
    if (listed || !peerBusy(p)) {
      if (listed) item({ icon: 'plus', label: '목록에 다시 표시', run: () => showPeer(p) });
      else item({ icon: 'eye-off', label: '목록에서 숨기기', run: () => hidePeer(p) });
    }
    // 메뉴가 창보다 길어 아래가 잘렸으면 화살표로 알림
    const more = h('div', { class: 'ctx-more', attrs: { 'aria-hidden': 'true' } }, [TD.icon('arrow-down', 'sm')]);
    menu.append(more);
    const cue = () => more.classList.toggle('is-on', menu.scrollTop + menu.clientHeight < menu.scrollHeight - 2);
    menu.addEventListener('scroll', cue);
    const shownItems = () => TD.$$('button', menu).filter((el) => !el.closest('[hidden]'));
    const showRules = (open, pointer) => {
      const at = ruleButton.getBoundingClientRect().top;
      ruleGroup.hidden = !open;
      ruleButton.setAttribute('aria-expanded', String(open));
      if (pointer) {
        // 같은 자리를 한 번 더 눌러도 규칙이나 다른 항목이 눌리지 않게, 누른 항목은 움직이지 않음
        placeAround(at);
        ruleButton.focus({ preventScroll: true });
      } else {
        place();
        if (open) ruleGroup.scrollIntoView({ block: 'nearest' });
        (open ? $('[aria-checked="true"]', ruleGroup) : ruleButton).focus();
      }
      cue();
    };
    menu.addEventListener('keydown', (key) => {
      const items = shownItems();
      const i = items.indexOf(document.activeElement);
      const last = items.length - 1;
      const next = { ArrowDown: (i + 1) % items.length, ArrowUp: (i + last) % items.length, Home: 0, End: last };
      if (key.key === 'Tab') { closeRowMenu(); return; }
      if (key.key === 'Escape') closeRowMenu();
      else if (Object.hasOwn(next, key.key)) items[next[key.key]].focus();
      else if (key.key === 'ArrowRight' && document.activeElement === ruleButton) showRules(true);
      else if (key.key === 'ArrowLeft' && ruleGroup.contains(document.activeElement)) showRules(false);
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
    menuRule ||= findRule('#row-ctx');
    const style = (menuRule || menu).style;
    // 폭과 가로 위치는 규칙을 펼친 모습으로 한 번만 정함: 펼치고 접어도 누른 항목이 옆으로 움직이지 않음
    style.width = 'max-content';
    ruleGroup.hidden = false;
    style.width = menu.offsetWidth + 1 + 'px';
    // 번역이나 글꼴에 따라 설명이 여러 줄이 된다. 첫 클릭 전에 둘째 규칙과 스크롤 표시까지 자리를 확보한다.
    const secondBottom = ruleGroup.children[1].getBoundingClientRect().bottom - menu.getBoundingClientRect().top;
    const previewHeight = Math.ceil(secondBottom) + more.offsetHeight + menu.clientTop;
    ruleGroup.hidden = true;
    style.left = Math.max(6, Math.min(x, innerWidth - menu.offsetWidth - 6)) + 'px';
    const y = Math.min(keyboard ? anchor.bottom : e.clientY, innerHeight - 6 - previewHeight);
    const place = () => {
      style.maxHeight = 'calc(100vh - 12px)';
      style.top = Math.max(6, Math.min(y, innerHeight - menu.offsetHeight - 6)) + 'px';
    };
    /* 수신 규칙 항목의 위쪽이 화면의 at 에 그대로 있게 놓음. 자리가 모자라면 메뉴 안에서 스크롤 */
    const placeAround = (at) => {
      place();
      menu.scrollTop = 0;
      const offset = ruleButton.getBoundingClientRect().top - menu.getBoundingClientRect().top;
      const full = menu.offsetHeight - menu.clientHeight + menu.scrollHeight;
      const top = Math.max(6, at - offset), hidden = top + offset - at;
      style.top = top + 'px';
      style.maxHeight = Math.min(innerHeight - 6 - top, full - hidden) + 'px';
      menu.scrollTop = hidden;
    };
    place();
    cue();
    shownItems()[0].focus({ preventScroll: true });
  }
  /* 메뉴를 닫은 누름은 그것으로 끝남: 뒤에 있던 버튼(연결 끊기, 공유 일시 중지…)까지 눌리지 않게 그 클릭을 버림.
   * 메뉴 안에서 시작한 더블클릭의 두 번째 클릭도 같음(첫 클릭이 메뉴를 닫음) */
  let closingPress = false, clicksFrom = null; // clicksFrom: 지금 이어지는 클릭 묶음이 시작된 곳
  document.addEventListener('pointerdown', (e) => {
    if (!e.isPrimary) return;
    closingPress = false; // 클릭 없이 끝난 앞의 누름은 잊음
    if (!rowMenu || rowMenu.menu.contains(e.target)) return;
    closeRowMenu();
    if (e.button !== 0) return; // 다른 행의 우클릭은 그 행의 메뉴를 엶
    closingPress = true;
    e.stopPropagation();
  }, true);
  for (const type of ['pointercancel', 'keydown']) document.addEventListener(type, () => { closingPress = false; }, true);
  window.addEventListener('click', (e) => {
    if (!e.detail) return; // 키보드와 화면 낭독기
    const inMenu = !!rowMenu?.menu.contains(e.target), closed = closingPress;
    closingPress = false;
    if (e.detail === 1) clicksFrom = inMenu ? 'menu' : closed ? 'closing' : null;
    if (!closed && (inMenu || e.detail === 1 || clicksFrom !== 'menu')) return;
    e.preventDefault();
    e.stopImmediatePropagation();
  }, true);
  window.addEventListener('dblclick', (e) => { if (clicksFrom && !rowMenu?.menu.contains(e.target)) { e.preventDefault(); e.stopImmediatePropagation(); } }, true);
  document.addEventListener('focusin', (e) => { if (rowMenu && !rowMenu.menu.contains(e.target)) closeRowMenu(false); });
  window.addEventListener('scroll', (e) => { if (rowMenu && e.target !== rowMenu.menu) closeRowMenu(); }, true);
  window.addEventListener('resize', () => closeRowMenu());
  window.addEventListener('blur', () => closeRowMenu());

  /* ---------- 목록 위에 고정 ---------- */
  /* 마지막 화면 배치처럼 이 PC의 화면 저장소에 둠 — 서비스의 설정 파일은 모르는 항목을 버림 */
  const PIN_KEY = 'td.pinnedPeers';
  const isPinned = (peerId) => TD.peerSetting(PIN_KEY, peerId) === true;
  function setPinned(p, on) {
    TD.savePeerSetting(PIN_KEY, p.peerId, on || undefined);
    if (isPinned(p.peerId) !== on) TD.toast(t('고정 상태를 저장하지 못했습니다'), 'err', { key: 'pin' });
    renderList();
  }

  /* ---------- 렌더 ---------- */
  /* 검색(#q): 별칭 · 호스트명 · IP · MagicDNS · OS */
  const hay = (p) => [aliasOf(p.peerId) || '', p.hostName, p.tailscaleIp, p.dnsName, p.os].join(' ').toLowerCase();
  function filtered() {
    const q = S.q.trim().toLowerCase();
    const base = S.peers.filter((p) => !q || hay(p).includes(q));
    const matched = TD.launcherFilters
      ? TD.launcherFilters.filterPeers(base, currentFilter(), {
          tierOf: (p) => inboundOf(p.peerId),
          isLocked: (p) => isLocked(p.peerId),
          isViewOnly: (p) => isViewOnlyPeer(p.peerId),
          isBusy: (p) => peerBusy(p),
        })
      : base;
    return matched.sort((a, b) => (isPinned(b.peerId) - isPinned(a.peerId)) || (b.online - a.online));
  }
  const progVal = (r) => String(Math.round(1000 * Math.max(0, r.deadline - performance.now()) / (r.total || APPROVAL_MS)));
  const progEl = (r) => h('progress', { class: 'prog', attrs: { max: '1000', value: progVal(r), 'aria-hidden': 'true' } });
  /* 부제: MagicDNS(예: office-desktop.shrimp-home.ts.net) · IP 열이 숨는 좁은 창에서는 CSS 가 IP 로 바꿔 보여 줌 */
  function subLine(p, r) {
    // 실패한 이유는 알림이 사라진 뒤에도 행에 남김 (줄바꿈 · 잘리지 않음)
    if (r.phase === 'failed' && r.error) return [h('small', { class: 'sub-err', text: r.error })];
    // 별칭이 있으면 "원래호스트명 · MagicDNS"
    const dns = (p.dnsName || '').replace(/\.$/, '');
    const al = aliasOf(p.peerId);
    const pre = al ? p.hostName + ' · ' : '';
    return [
      h('small', { class: 'ell sub-dns', text: pre + (dns || p.tailscaleIp), attrs: { 'data-tip': (al ? t('원래 이름 {host}', { host: p.hostName }) + '\n' : '') + (dns ? dns + '\n' : '') + (p.os || '') } }),
      h('small', { class: 'ell sub-ip', text: pre + p.tailscaleIp }),
    ];
  }
  /* 한 행. tucked = 펼친 숨김 구역의 흐린 행: 상태 칸 없이 [다시 표시]만 (우클릭 메뉴 · 더블클릭 연결은 그대로) */
  function peerRow(p, tucked) {
    const r = row(p.peerId);
    const busy = r.phase === 'connecting';
    const title = nameOf(p);
    const label = aliasOf(p.peerId) ? title + ' (' + p.hostName + ')' : title;
    const voCap = isViewOnlyPeer(p.peerId);
    const keyExp = keyExpiryState(p);
    const voChip = voCap
      ? h('span', { class: 'vo-chip', attrs: { 'data-tip': t('이 PC에서 들어오는 연결을 항상 보기 전용으로 제한합니다') } }, [
          TD.icon('input-off', true),
          h('span', { text: t('보기 전용') }),
        ])
      : null;
    const keyChip = keyExp
      ? (keyExp.kind === 'expired'
          ? h('span', {
              class: 'key-chip is-expired',
              data: { keyExpiry: 'expired' },
              attrs: { 'data-tip': t('Tailscale 로그인이 만료되었습니다 · 그 PC에서 Tailscale에 다시 로그인하세요') },
            }, keyChipParts(keyExp))
          : h('span', {
              class: 'key-chip is-soon',
              data: { keyExpiry: 'soon', days: String(keyExp.days) },
              attrs: { 'data-tip': t('Tailscale 로그인이 {days}일 후 만료됩니다 · 그 전에 그 PC에서 Tailscale에 다시 로그인하세요', { days: keyExp.days }) },
            }, [
              ...keyChipParts(keyExp),
              keyExp.expiryUnix != null ? h('button', {
                class: 'key-chip-x',
                type: 'button',
                data: { dismissKey: p.peerId },
                attrs: { 'aria-label': t('로그인 만료 알림 닫기'), 'data-tip': t('로그인 만료 알림 닫기') },
                on: { click: (e) => { e.stopPropagation(); dismissKeyExpiry(p, keyExp.expiryUnix); } },
              }, [TD.icon('close', true)]) : null,
            ]))
      : null;
    return h('li', {
      class: 'prow' + (r.phase === 'live' || (p.online && !looksOld()) ? '' : ' off') + (r.phase === 'live' ? ' live' : '') + (busy ? ' busy' : '') + (r.phase === 'failed' ? ' failed' : '') + (aliasOf(p.peerId) ? ' aliased' : '') + (hostFor(p) ? ' hosting' : '') + (tucked ? ' is-hidden' : ''),
      attrs: { tabindex: '0', 'aria-haspopup': 'menu', 'aria-label': spokenRow(p, r, label, tucked), 'aria-busy': busy ? 'true' : null },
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
        h('span', { class: 'dot ' + dotTone(p), attrs: { 'aria-hidden': 'true' } }),
        h('span', { class: 'pname' }, [
          h('span', { class: 'pname-row' }, [
            h('strong', { class: 'ell', text: title, attrs: title.length > 18 ? { 'data-tip': title } : null }),
            isPinned(p.peerId) ? h('span', { class: 'pin-mark', attrs: { 'data-tip': t('맨 위에 고정됨') } }, [TD.icon('pin', true)]) : null,
            accessChip(p),
            voChip,
            keyChip,
          ].filter(Boolean)),
        ].concat(subLine(p, r))),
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
  let lastListSig = null;
  function peerSig(p, tucked, now) {
    const r = S.rows.get(p.peerId);
    const rem = savedFor(p);
    const remMin = rem ? Math.ceil((rem.expiresAtUnix * 1000 - now) / 60000) : 0;
    const ke = keyExpiryState(p);
    return [
      tucked ? 1 : 0,
      isPinned(p.peerId) ? 1 : 0,
      p.peerId,
      p.hostName || '',
      aliasOf(p.peerId) || '',
      p.tailscaleIp || '',
      p.dnsName || '',
      p.os || '',
      p.online ? 1 : 0,
      p.connectionKind || '',
      p.latencyMs ?? '',
      p.screenLocked ? 1 : 0,
      p.unattendedReady ? 1 : 0,
      r ? [r.phase, r.stage || '', r.error || '', (r.openIds || []).length, r.stage === 'approval' ? r.deadline : 0].join('~') : 'idle',
      inboundOf(p.peerId),
      isLocked(p.peerId) ? 1 : 0,
      isViewOnlyPeer(p.peerId) ? 1 : 0,
      rem ? [rem.expiresAtUnix, rem.viewOnly ? 1 : 0, needsAuthentication(rem) ? 1 : 0, remMin].join('~') : '',
      ke ? (ke.kind === 'expired' ? 'exp' : 'soon:' + ke.days + ':' + (ke.expiryUnix ?? '')) : '',
    ].join('\x1f');
  }
  function renderList() {
    // "Already connecting" is true only as long as it is.
    for (const r of S.rows.values()) if (r.busyNote && r.phase !== 'connecting') { r.busyNote.close(); r.busyNote = null; }
    // Nor is there anything to try again with a PC that is connecting, connected, offline or gone.
    for (const [id, r] of S.rows) {
      if (r.retryNote && (['connecting', 'live'].includes(r.phase) || !S.peers.some((p) => p.peerId === id && !unreachable(p)))) { r.retryNote.close(); r.retryNote = null; }
    }
    if (!S.loaded) return; // 첫 응답 전에는 정적 스켈레톤 유지
    const now = Date.now();
    renderIndex = buildRenderIndex(now);
    if (keptPin && !keptPin.held()) keptPin.drop();
    try {
      const ids = renderIndex.hiddenSet;
      const list = filtered();
      const shown = list.filter((p) => !isHidden(p, ids));
      const tucked = list.filter((p) => isHidden(p, ids)); // 숨긴 PC 중 검색어와 일치하는 것
      const hiddenTotal = S.peers.filter((p) => isHidden(p, ids)).length;
      const hasFilter = TD.launcherFilters ? TD.launcherFilters.countActive(currentFilter()) > 0 : false;
      const hiddenInScope = hasFilter ? tucked.length : hiddenTotal;
      if (!hiddenInScope) S.hiddenOpen = false;
      const open = S.hiddenOpen, searching = !!S.q.trim();
      const allHidden = !open && !searching && !hasFilter && hiddenTotal > 0 && hiddenTotal === S.peers.length;
      const hs = hostSession();
      const headSig = [
        TD.i18n?.lang || '',
        S.q.trim(),
        open ? 1 : 0,
        hasFilter ? 1 : 0,
        hiddenTotal,
        tucked.length,
        S.peers.length,
        allHidden ? 1 : 0,
        looksOld() ? checkedText() : '',
        outdated() ? 1 : 0,
        S.app?.deviceAccess?.host?.defaultInboundPolicy || '',
        tagListMessage(),
        hs ? [hs.peerId, hs.state, pauseOf(hs), hs.viewOnly ? 1 : 0, connectionUnchecked() ? 1 : 0].join('~') : '',
      ].join('\x1f');
      const sigParts = [headSig];
      for (const p of shown) sigParts.push(peerSig(p, false, now));
      if (open && tucked.length) {
        sigParts.push('__TUCKED__');
        for (const p of tucked) sigParts.push(peerSig(p, true, now));
      }
      const sig = sigParts.join('\x1e');
      if (sig === lastListSig) {
        syncBusyTimer();
        return;
      }
      lastListSig = sig;
      closeRowMenu();
      const fk = document.activeElement && document.activeElement.dataset ? document.activeElement.dataset.fk : null;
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
        const reason = tagListMessage();
        const title = noPeers ? reason || '연결할 PC가 없습니다' : hasFilter && !searching ? '조건에 맞는 PC가 없습니다' : '검색 결과 없음';
        $('#empty-title').textContent = t(title);
        $('#empty-steps').hidden = !noPeers || !!reason;
        $('#empty-refresh').textContent = offerTagSettings(reason) ? t('태그 제한 설정') : noPeers ? t('새로고침') : (hasFilter ? t('검색 · 필터 지우기') : t('검색 지우기'));
      }
      // 바닥 줄: 숨긴 PC 가 없으면 숨김 · 모두 숨긴 안내가 떠 있으면 같은 버튼이 거기 있으므로 숨김
      const bar = $('#hidden-bar'), toggle = $('#hidden-toggle'), restoreAll = $('#hidden-restore-all');
      const setText = (el, text) => { if (el.textContent !== text) el.textContent = text; };
      bar.hidden = !hiddenInScope || allHidden;
      setText(toggle, open ? t('숨긴 PC 접기') : searching && tucked.length ? t('검색어와 일치하는 숨긴 PC {n}대 보기', { n: tucked.length }) : t('숨긴 PC {n}대 보기', { n: hiddenInScope }));
      toggle.setAttribute('aria-expanded', String(open));
      setText(restoreAll, t('모두 다시 표시'));
      restoreAll.hidden = !open;
      syncBusyTimer();
    } finally {
      renderIndex = null;
    }
  }
  /* ---------- 목록에서 PC 숨기기 ---------- */
  function adoptPrefs(next) {
    if (next && S.app) S.app.uiPreferences = TD.settings.takePrefs(next);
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
    try { await TD.settings.withProof(() => fn(...args)); } catch (e) { TD.toast(ipc.errText(e), 'err', { key: 'peer-hide' }); } finally { hideBusy = false; }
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
    hideNote(t('{name} 항목을 목록에서 숨겼습니다', { name: nameOf(p) }), async () => adoptPrefs(await ipc.setPeerHidden(p.peerId, false)));
  });
  const showPeer = guarded(async (p) => {
    const buttons = () => TD.$$('#list > .prow.is-hidden .acts .btn');
    const at = buttons().findIndex((b) => b.dataset.fk === p.peerId + ':unhide');
    adoptPrefs(await ipc.setPeerHidden(p.peerId, false));
    if (lost()) { const left = buttons(); (left[at] || left[at - 1] || $('#list li[data-peer="' + CSS.escape(p.peerId) + '"]'))?.focus({ preventScroll: true }); }
    hideNote(t('{name} 항목을 목록에 다시 표시합니다', { name: nameOf(p) }));
  });
  /* ---------- 지속 중첩 필터 저장 (시안 1) ---------- */
  let filterUi = null;
  function saveFilter(next) {
    if (!S.app) return;
    const normalized = TD.launcherFilters ? TD.launcherFilters.normalizeFilter(next) : next;
    const show = () => { renderList(); filterUi?.sync(currentFilter()); };
    // 저장되지 않은 필터를 화면에 남기지 않음 · 그 사이 더 새로운 변경이 있으면 그쪽을 따름
    savePrefs({ launcherFilter: normalized }, 'launcher-filter', (e) => {
      show();
      TD.toast(ipc.errText(e), 'err', { key: 'launcher-filter' });
    }).then(() => filterUi?.sync(currentFilter()));
    show();
  }
  const showAllHidden = guarded(async () => {
    const before = hiddenIds().slice();
    if (!before.length) return;
    const visible = new Set(S.peers.filter((p) => isHidden(p, before)).map((p) => p.peerId));
    const n = visible.size;
    if (!n || S.app?.tailnet?.peerTagPolicyUnavailable) return;
    // Clearing the current list must not reveal out-of-scope PCs when the tag gate is removed.
    const scoped = tagLimited() || !S.app?.deviceAccess?.host;
    adoptPrefs(await ipc.setHiddenPeers(scoped ? before.filter((id) => !visible.has(id)) : []));
    if (lost()) $('#list > .prow')?.focus({ preventScroll: true });
    hideNote(t('숨긴 PC {n}대를 모두 다시 표시합니다', { n }), async () => adoptPrefs(await ipc.setHiddenPeers(before)));
  });
  /* ---------- PC별 접근 규칙 바꾸기 ----------
   * apply* = 저장 + 화면 동기화(설정 시트와 공용, 실패는 던짐) · set* = 우클릭 메뉴용(결과를 토스트로) */
  const applyLocked = async (peerId, locked) => { adoptPrefs(await ipc.setPeerLocked(peerId, locked)); };
  function adoptAccessHost(host, updatePeers = false) {
    if (!host || !S.app?.deviceAccess) return;
    const prior = peerTagPolicy();
    S.app.deviceAccess.host = host;
    checkTagAccess(S.app.tailnet, prior);
    if (!updatePeers && !S.app.tailnet.peerTagPolicyUnavailable && TD.peerTags.sameRules(prior, peerTagPolicy())) return;
    // Do not leave a disallowed row usable while the paired snapshot is on its way.
    ++refreshSeq;
    tagListPending = true;
    takePeers(S.app.tailnet);
    renderList();
  }
  /* 반환: 이 변경으로 수신 세션(peerId 를 주면 그 PC 의 세션)이 실제로 끝났는지 (스냅숏으로 확인) */
  async function applyPolicy(save, peerId, updatePeers = false) {
    const before = hostSession();
    const mine = before && (!peerId || before.peerId === peerId) ? before.sessionId : null;
    if (mine) HL.busy.add('policy'); // 세션 종료 알림은 호출한 쪽의 결과 토스트 하나로 합침
    try {
      const host = await save();
      ++accessRevision; // 저장 전에 떠난 스냅숏이 새 규칙을 덮지 않게
      adoptAccessHost(host, updatePeers);
      await syncSessions();
    } catch (e) {
      // Authentication precedes mutation. Keep the preview intact for its PIN/OTP
      // continuation, but fail closed on an ambiguous result after a possible write.
      if (updatePeers && !ipc.rawErr(e).startsWith('[td:settings.authRequired]')) {
        ++accessRevision;
        markTagListUnknown();
        await syncSessions();
      }
      throw e;
    } finally { HL.busy.delete('policy'); renderHostLive(); renderList(); }
    resyncAt = 0; resyncApprovals(); // 백엔드가 거절한 승인 요청 창을 닫음 (신뢰 해제 · 기본 정책 변경으로도 차단될 수 있음)
    if (updatePeers && (tagListPending || S.app?.tailnet?.peerTagPolicyUnavailable)) throw new Error('Peer tag policy unavailable');
    return !!mine && hostSession()?.sessionId !== mine;
  }
  const applyInbound = (peerId, policy) => applyPolicy(() => ipc.setPeerInboundPolicy(peerId, policy), peerId);
  const applyDefaultInbound = (policy) => applyPolicy(() => ipc.setDefaultInboundPolicy(policy));
  async function applyPeerTagPolicy(policy) {
    await applyPolicy(async () => {
      const host = await ipc.setPeerTagPolicy(policy);
      if (host?.peerTagPolicySupported !== true || !TD.peerTags.valid(host.peerTagPolicy) ||
          !TD.peerTags.sameRules(policy, host.peerTagPolicy)) throw new Error('Peer tag policy unavailable');
      return host;
    }, null, true);
    if (!TD.peerTags.sameRules(policy, peerTagPolicy())) throw new Error('Peer tag policy unavailable');
  }
  async function applyViewOnly(peerId, viewOnlyOnly) {
    const before = hostSession();
    const mine = before && before.peerId === peerId ? before.sessionId : null;
    if (mine) HL.busy.add('policy');
    let endedSession = false;
    try {
      const res = await ipc.setPeerViewOnly(peerId, viewOnlyOnly);
      ++accessRevision;
      // The rules of this PC. An empty peerRules is left out, so `enabled` tells that it is an answer.
      if (typeof res?.deviceAccess?.enabled === 'boolean') adoptAccessHost(res.deviceAccess);
      endedSession = res?.endedSession === true;
      await syncSessions();
    } finally { HL.busy.delete('policy'); renderHostLive(); renderList(); }
    resyncAt = 0; resyncApprovals();
    return endedSession || (!!mine && hostSession()?.sessionId !== mine);
  }
  const inboundNote = (name, policy, ended) => (
    policy === 'blocked' ? (ended ? t('{name}의 원격 수신을 차단하고 현재 연결을 끊었습니다', { name }) : t('{name}의 원격 수신을 차단했습니다', { name }))
      : policy === 'alwaysApprove' ? (ended ? t('{name}의 접속은 항상 승인을 받도록 설정하고 현재 연결을 끊었습니다', { name }) : t('{name}의 접속은 항상 승인을 받도록 설정했습니다', { name }))
        : policy === 'trusted' ? t('{name}에 신뢰 기기 표시를 했습니다', { name })
          : ended ? t('{name}의 접속을 기본 설정으로 되돌리고 현재 연결을 끊었습니다', { name }) : t('{name}의 접속을 기본 설정으로 되돌렸습니다', { name }));
  let accessToast = null;
  const accessNote = (msg) => { accessToast?.close(); accessToast = TD.toast(msg, 'ok', { key: 'peer-access' }); };
  let accessBusy = false;
  const guardedAccess = (fn) => async (...args) => {
    if (accessBusy) return;
    accessBusy = true;
    try { await fn(...args); } catch (e) { TD.toast(ipc.errText(e), 'err', { key: 'peer-access' }); } finally { accessBusy = false; }
  };
  const setLocked = guardedAccess(async (p, locked) => {
    await TD.settings.withProof(() => applyLocked(p.peerId, locked));
    accessNote(locked ? t('{name} 연결을 잠갔습니다', { name: nameOf(p) }) : t('{name} 연결 잠금을 해제했습니다', { name: nameOf(p) }));
  });
  const setInbound = guardedAccess(async (p, policy) => {
    const ended = await TD.settings.withProof(() => applyInbound(p.peerId, policy));
    accessNote(inboundNote(nameOf(p), policy, ended));
  });
  const setViewOnlyPeer = guardedAccess(async (p, next) => {
    const ended = await TD.settings.withProof(() => applyViewOnly(p.peerId, next));
    const name = nameOf(p);
    accessNote(ended
      ? t('{name}에 보기 전용 제한을 적용하고 현재 연결을 끊었습니다', { name })
      : next
        ? t('{name}에 보기 전용 제한을 적용했습니다', { name })
        : t('{name}의 보기 전용 제한을 해제했습니다', { name }));
  });
  const revokeHostGrants = guardedAccess(async (p, grants) => {
    await TD.settings.withProof(() => revokeEach(grants));
    accessNote(t('{name}의 24시간 인증 유지를 철회했습니다', { name: nameOf(p) }));
  });
  async function revokeEach(grants) {
    let firstErr = null;
    try {
      for (const grant of grants) {
        try {
          const host = await ipc.revokeRememberedDevice(grant.id);
          ++accessRevision;
          adoptAccessHost(host);
        } catch (err) {
          // One cancelled or inconclusive Windows prompt must end the batch.
          // withProof reads back uncertain results without replaying the write.
          const code = TD.i18n.code(ipc.rawErr(err));
          if (['prelogin.uacCancelled', 'prelogin.timeout', 'prelogin.unclear', 'host.elevationUnclear'].includes(code)) throw err;
          if (!firstErr) firstErr = err;
        }
      }
    } finally {
      renderList();
      TD.settings?.render?.();
    }
    if (firstErr) throw firstErr;
  }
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
  let disarmTimer = 0;
  function syncDisarmTimer() {
    const host = S.app && S.app.host;
    const active = !!(host?.enabled && Number.isFinite(host.hostDisarmAtUnix) && host.hostDisarmAtUnix * 1000 > Date.now());
    if (active && !disarmTimer) disarmTimer = setInterval(() => { renderSelf(); renderHostLive(); }, 15000);
    else if (!active && disarmTimer) { clearInterval(disarmTimer); disarmTimer = 0; }
  }
  /* If the service stops before it was read, no event tells it: nothing changed for the app. So look again meanwhile. */
  let readFailed = false; // the newest reading: what was missed meanwhile is told by no other event
  let doubtTimer = 0, looking = false, looks = 0; // one reading at a time
  const unread = () => pendingPause?.after != null || [...unsettled].some((mark) => mark.after != null); // answered, but the host was not read since
  const LOOKS = 5; // after so many in vain it is not "checking" any more, and the next ones come less often
  function lookAgain(wanted) {
    if (!wanted) { clearTimeout(doubtTimer); doubtTimer = 0; looks = 0; return; }
    if (doubtTimer || looking) return;
    doubtTimer = setTimeout(async () => {
      doubtTimer = 0; looking = true;
      try { await (S.app ? syncSessions() : load()); } finally { looking = false; looks += 1; }
      renderSelf();
      if (looks === LOOKS) TD.settings.render();
    }, looks < LOOKS ? 2000 : 15000);
  }
  function renderSelf() {
    const tn = S.app && S.app.tailnet, host = S.app && S.app.host;
    const doubt = TD.settings.hostDoubt(S.app);
    lookAgain(readFailed || tagListPending || TD.settings.hostSyncNeeded() || unread() || host?.hostUnclear || (!!doubt && !host.connectionUnchecked)); // an event tells the end of connectionUnchecked
    const off = doubt ? t('원격 허용') + ' · ' + t(doubt === 'unknown' ? '확인할 수 없음' : '확인 중') : t('원격 허용 꺼짐');
    const el = $('#self');
    const ip = (tn && tn.selfIp) || '100.—.—.—';
    const silent = TD.settings.notReceiving(S.app);
    const on = !!host?.enabled && !doubt, listening = on && !!host.bindIp;
    const down = !tn?.running || looksOld();
    $('#self-dot').className = 'dot ' + (down ? 'err' : silent ? 'warn' : listening ? 'ok' : '');
    $('#self-ip').textContent = ip;
    $('#self-off').hidden = !host || (on && !silent);
    $('#self-off').textContent = silent ? silent.short : off;
    // The list says already that Tailscale is off.
    const whySilent = !silent ? [] : down && silent.why === 'tailscale' ? [silent.long] : [silent.long, silent.reason, silent.advice];
    el.classList.toggle('is-long', ip.length > 11); // 좁은 타이틀바에서만 쓰임 (launcher.css)
    el.dataset.tip = down ? t(tn?.running ? S.notice?.msg || 'Tailscale 응답 없음' : 'Tailscale이 실행 중이 아닙니다')
      : t('내 PC {host} · {tailnet}', { host: tn.selfHostName || '', tailnet: tn.tailnetName || '' }) + '\n'
        + (silent ? '' : listening ? t('수신 대기 {addr} · LAN 미노출', { addr: host.bindIp + ':' + host.port }) + (host.firewallRuleActive ? '' : ' · ' + (TD.settings.unreadRule(host) ? t('방화벽 규칙 확인 안 됨') : t('방화벽 규칙 꺼짐')))
          : on ? t('수신 주소 확인 중')
          : host && host.firewallRuleActive && !doubt ? t('원격 허용 꺼짐 · 방화벽 규칙만 켜져 있어 다른 PC가 연결할 수 없습니다') : off);
    let name = t('내 Tailscale IP {ip}', { ip }) + ', ' + (silent ? whySilent.join(' · ') : listening ? t('원격 허용 켜짐') : on ? t('수신 주소 확인 중') : off);
    if (silent) el.dataset.tip = el.dataset.tip.trimEnd() + '\n' + whySilent.join('\n');
    // v1.3 Feature ④ 호스트 자동 해제 카운트다운 칩
    const disarmChip = $('#disarm-chip');
    const disarmUntil = host?.enabled && Number.isFinite(host.hostDisarmAtUnix) && host.hostDisarmAtUnix * 1000 > Date.now()
      ? host.hostDisarmAtUnix : null;
    if (disarmChip) {
      disarmChip.hidden = !disarmUntil;
      if (disarmUntil) {
        const remSec = Math.max(0, Math.ceil((disarmUntil * 1000 - Date.now()) / 1000));
        const hh = String(Math.floor(remSec / 3600)).padStart(2, '0');
        const mm = String(Math.floor((remSec % 3600) / 60)).padStart(2, '0');
        const label = t('자동 해제 {time}', { time: `${hh}:${mm}` });
        if (disarmChip.textContent !== label) disarmChip.textContent = label;
        const tip = t('원격 허용 자동 해제 · 클릭하면 1시간 연장합니다');
        disarmChip.dataset.tip = tip;
        disarmChip.setAttribute('aria-label', label + ' · ' + tip);
        el.dataset.tip += '\n' + label; // 좁은 창에서는 칩이 숨음 (launcher.css)
        name += ', ' + label;
      }
    }
    el.dataset.tip += '\n' + t('누르면 설정 › 원격 수신 보안이 열립니다');
    el.setAttribute('aria-label', name);
    syncDisarmTimer();
    // 설정 경고 = ⚙ 주황 점
    const w = Object.values(TD.settings.warnings(S.app));
    const sb = $('#settings-btn');
    sb.classList.toggle('warn', w.length > 0);
    sb.dataset.tip = w.length ? t('설정') + ' · ' + w[0] : t('설정 · Ctrl+,');
  }
  let lastNoticeSig = null;
  function renderNotice() {
    const b = $('#notice');
    const tn = S.app && S.app.tailnet;
    let msg = null, detail = null, raw = '';
    const coded = !!(tn && tn.warning && TD.i18n.code(tn.warning));
    const warnText = tn && tn.warning ? (coded ? ipc.errText(tn.warning) : tn.warning) : '';
    if (S.notice) { msg = t(S.notice.msg); detail = S.notice.tip; raw = S.notice.raw || ''; }
    else if (tn && !tn.installed) { msg = t('Tailscale이 설치되어 있지 않습니다'); detail = t('tailscale.com에서 Windows 클라이언트를 설치하고 로그인하세요.'); }
    else if (tn && !tn.running) { msg = t('Tailscale이 실행 중이 아닙니다'); detail = coded ? warnText : t('Tailscale 앱에서 연결을 켜 주세요.'); raw = coded ? '' : warnText; } // 명령어 원문은 풍선 도움말에만
    else if (tn?.stale) {
      msg = t('Tailscale 응답 없음');
      if (!tagLimited() && !tn.peerTagPolicyUnavailable) detail = t('마지막으로 확인된 목록입니다 · 지금은 다를 수 있습니다');
    }
    else if (tn && warnText) { msg = t('Tailscale 경고'); detail = warnText; }
    const sig = msg ? (TD.i18n?.lang || '') + '\x1f' + msg + '\x1f' + (detail || '') + '\x1f' + raw : '';
    if (sig === lastNoticeSig) return;
    lastNoticeSig = sig;
    b.hidden = !msg;
    if (!msg) return;
    b.replaceChildren(TD.icon('warn'), h('span', { class: 'n-msg grow', attrs: raw ? { 'data-tip': raw } : null }, [h('strong', { class: 'ell', text: msg }), detail ? h('span', { text: detail }) : null]),
      h('button', { class: 'btn ghost sm', type: 'button', on: { click: retry } }, [TD.icon('retry', true), t('다시 시도')]));
  }


  /* ---------- v1.1 "내 PC에 연결 중" 라이브 띠 (#host-live) ----------
   * 노드는 한 번만 만들고 글자 · 속성만 바꿉니다 → 버튼 포커스 유지 · aria-live 는 바뀐 글자만 읽음. */
  const HL = { el: null, busy: new Set() };
  /* 누르는 사이 버튼의 동작이나 세션이 바뀔 수 있음. 누르기 시작할 때 보인 것(was)이 클릭의 뜻임.
   * 화면 낭독기의 클릭처럼 누르는 과정이 없으면 지금 보이는 것으로 함 */
  function onPress(button, shows, act) {
    let began = null;
    const begin = (e, pointer) => { if (!e.repeat) began = { pointer, was: shows() }; };
    button.addEventListener('pointerdown', (e) => begin(e, true));
    button.addEventListener('keydown', (e) => {
      if (e.key === ' ' || e.key === 'Enter') begin(e, false);
      // Enter 를 누르고 있으면 클릭이 되풀이되어, 멈춘 공유가 다시 시작될 수 있음
      if (e.key === 'Enter' && e.repeat) e.preventDefault();
    });
    button.addEventListener('blur', () => { if (began && !began.pointer) began = null; });
    button.addEventListener('click', (e) => {
      const pointer = !!e.pointerType, now = shows();
      const was = began && began.pointer === pointer ? began.was : pointer ? null : now;
      began = null;
      if (was) act(was, now);
    });
  }
  const showsPrivacy = () => { const hs = hostSession(); return { pause: pauseOf(hs) !== 'paused', id: hs?.sessionId, number: hs?.pause }; };
  const showsDisconnect = () => { const hs = hostSession(); return { hs, id: hs?.sessionId, unchecked: connectionUnchecked() }; };
  function buildHostLive() {
    const box = $('#host-live');
    const privacy = h('button', { class: 'btn sm', type: 'button', id: 'host-privacy-btn', attrs: { 'aria-pressed': 'false' } }, [TD.icon('eye-off', true), h('span', { class: 'hl-btn-t' })]);
    const disc = h('button', { class: 'btn sm danger', type: 'button', id: 'host-disconnect-btn' }, [TD.icon('disconnect', true), h('span', { class: 'hl-btn-t' })]);
    // 다시 시작과 끊기는 누르는 사이 달라졌으면 버림. 일시 중지는 늘 보냄
    onPress(privacy, showsPrivacy, (was, now) => { if (was.pause || (!now.pause && was.id === now.id)) setHostPrivacy(was.pause, was.id, was.number); });
    onPress(disc, showsDisconnect, (was, now) => { if (was.id === now.id && was.unchecked === now.unchecked) disconnectHost(was.hs); });
    HL.el = {
      box, privacy, disc,
      dot: h('span', { class: 'dot hl-dot', attrs: { 'aria-hidden': 'true' } }),
      label: h('span', { class: 'hl-label' }),
      name: h('strong', { class: 'hl-name ell' }),
      ip: h('span', { class: 'hl-ip mono' }),
      mode: h('span', { class: 'hl-pill', id: 'host-live-mode' }),
      badges: h('span', { class: 'hl-badges', id: 'host-live-badges' }),
      warning: h('span', { class: 'hl-pause-warning', attrs: { role: 'status', 'aria-atomic': 'true' } }),
      note: h('span', { class: 'hl-note' }),
    };
    const e = HL.el;
    box.replaceChildren(
      h('div', { class: 'hl-main' }, [e.dot, h('span', { class: 'hl-who' }, [e.label, e.name, e.ip]), h('span', { class: 'hl-tags' }, [e.mode, e.badges]), e.note, e.warning]),
      h('div', { class: 'hl-acts' }, [privacy, disc]),
    );
  }
  let hostedId = '';
  function renderHostLive() {
    const last = hostSession(), unchecked = connectionUnchecked();
    // An unchecked host can report its identity for the first time during a pause.
    if (pendingPause && pendingPause.id == null && last) pendingPause.id = last.sessionId;
    // A host status event may precede the session event. Only a complete
    // host + session read can rule out an as-yet unidentified connection.
    if (pendingPause?.id != null && pendingPause.id !== last?.sessionId) {
      pausePresses += 1;
      finishPause();
      HL.el?.warning.replaceChildren();
    } else if (pendingPause?.after != null && pauseOf(last) === 'paused') {
      finishPause();
    }
    if (hostedId !== (last?.sessionId || '')) { hostedId = last?.sessionId || ''; void TD.settings.readScreens(); } // it may add or remove virtual monitors
    const box = $('#host-live');
    if ((!last && !unchecked) || !S.loaded) { box.hidden = true; document.body.classList.remove('has-host'); return; }
    if (!HL.el) buildHostLive();
    const e = HL.el;
    const hs = last || {};
    const name = last ? nameById(hs.peerId, hs.peerName) : '';
    // 모르는 동안에는 마지막 상태를 지금 상태처럼 보이지 않음
    const reconnecting = !unchecked && hs.state === 'reconnecting', pause = pauseOf(hs), paused = pause === 'paused', doubtful = !!pause && !paused;
    const unconfirmed = pendingPause?.warned && !paused;
    if (unconfirmed) {
      const label = t('중지 미확인'), risk = t('상대에게 내 화면이 보이고 있을 수 있습니다');
      if (e.warning.textContent !== label + ' ' + risk) {
        const badge = TD.badge(label, 'warn');
        badge.dataset.badge = 'pause-unconfirmed';
        e.warning.replaceChildren(badge, ' ' + risk);
      }
    } else if (e.warning.hasChildNodes()) e.warning.replaceChildren();
    const maybe = !last && !!S.app.host.maybeConnected;
    const title = !unchecked ? t('내 PC에 연결 중') : last ? t('마지막으로 확인된 연결') : t('연결 상태를 확인할 수 없음');
    const set = (el, text) => { if (el.textContent !== text) el.textContent = text; };
    box.hidden = false;
    document.body.classList.add('has-host');
    box.classList.toggle('paused', paused || (unchecked && (!!last || maybe)));
    box.classList.toggle('neutral', unchecked && !last && !maybe);
    box.setAttribute('aria-label', name ? title + ' · ' + name : title);
    e.dot.className = 'dot hl-dot ' + (reconnecting || pause || maybe || (unchecked && last) ? 'warn' : unchecked ? '' : 'ok');
    set(e.label, title);
    set(e.name, name);
    set(e.note, maybe ? t('누가 연결되어 있을 수 있습니다') : last && TD.settings.timerOver(S.app.host) ? t('이 연결이 끝나면 원격 허용이 꺼집니다.') : '');
    e.name.dataset.tip = name !== TD.safeDisplay(hs.peerName) ? name + ' (' + TD.safeDisplay(hs.peerName) + ')' : name;
    set(e.ip, TD.safeDisplay(hs.peerIp || ''));
    e.mode.hidden = unchecked;
    set(e.mode, hs.viewOnly ? t('보기 전용') : t('원격 제어'));
    e.mode.className = 'hl-pill ' + (hs.viewOnly ? 'view' : 'ctl');
    e.mode.dataset.tip = hs.viewOnly ? t('이 PC가 내 PC 화면을 보고 있습니다 (보기 전용)') : t('이 PC가 내 PC를 원격 제어하고 있습니다');
    // 상태 배지: 달라졌을 때만 다시 만듦
    const badges = [
      unchecked && last ? ['unchecked', t('연결 상태를 확인할 수 없음'), 'warn', t('마지막으로 연결되어 있던 PC입니다 · 지금도 연결되어 있는지 확인할 수 없습니다')] : null,
      paused ? ['paused', t('공유 일시 중지됨'), 'warn', t('이 PC에 내 화면을 보여 주지 않고 입력도 받지 않습니다')] : null,
      doubtful ? [pause, doubtfulPause(pause)[0], 'warn', doubtfulPause(pause)[1]] : null,
      hs.hostCurtainActive && !unchecked ? ['curtain', t('이 PC 모니터 가려짐'), 'vio', t('상대가 이 PC의 모니터를 검게 가렸습니다 · Ctrl+Alt+Shift+Esc로 바로 해제할 수 있습니다')] : null,
      reconnecting ? ['reconnecting', t('재연결 중'), 'warn', t('연결이 잠시 끊겨 이 PC가 다시 연결되기를 기다리고 있습니다')] : null,
    ].filter(Boolean);
    const sig = badges.map((b) => b[0] + ':' + b[1]).join('|');
    if (e.badges.dataset.sig !== sig) {
      e.badges.dataset.sig = sig;
      e.badges.replaceChildren(...badges.map(([key, text, tone, tip]) => { const b = TD.badge(text, tone, tip); b.dataset.badge = key; return b; }));
    }
    const pBusy = HL.busy.has('privacy'), dBusy = HL.busy.has('disconnect');
    const pLabel = paused ? t('공유 다시 시작') : t('공유 일시 중지');
    set($('.hl-btn-t', e.privacy), pLabel);
    TD.setIcon(e.privacy, paused ? 'play' : 'eye-off');
    e.privacy.setAttribute('aria-pressed', String(paused));
    e.privacy.setAttribute('aria-label', paused ? t('{name}에게 화면 공유 다시 시작', { name }) : unchecked ? t('화면 공유 일시 중지') : t('{name}에게 화면 공유 일시 중지', { name }));
    e.privacy.dataset.tip = paused ? t('상대에게 내 화면을 다시 보여 주고 입력을 받습니다') : t('연결은 유지한 채 상대에게 내 화면을 숨기고 입력을 막습니다 · Ctrl+Alt+Shift+P');
    // A timeout allows another pause only. A resume still needs the outstanding command to settle.
    e.privacy.disabled = pBusy && (paused || (!!pendingPause && !pendingPause.retry));
    if (pBusy) e.privacy.setAttribute('aria-busy', 'true'); else e.privacy.removeAttribute('aria-busy');
    set($('.hl-btn-t', e.disc), t('연결 끊기'));
    // 모르는 동안에는 다른 PC가 끊길 수 있으므로 이름을 말하지 않음
    e.disc.setAttribute('aria-label', unchecked ? t('원격 연결 끊기') : t('{name} 연결 끊기', { name }));
    e.disc.hidden = !last;
    e.disc.dataset.tip = t('내 PC에 들어온 원격 연결을 바로 끊습니다');
    e.disc.disabled = dBusy;
    if (dBusy) e.disc.setAttribute('aria-busy', 'true'); else e.disc.removeAttribute('aria-busy');
  }
  // A numbered pause that has already ended cannot confirm a new request.
  function stalePause(next, prev) {
    if (!next || !prev || next.sessionId !== prev.sessionId) return false;
    if (next.pause < prev.pause) return true;
    if (!next.privacyPaused) return false;
    if (next.privacyPaused !== true) return true;
    if (next.pause == null) return prev.pause != null;
    return !Number.isSafeInteger(next.pause) || next.pause < 0 || (!prev.privacyPaused && next.pause === prev.pause);
  }
  function keepPause(next, prev) {
    return { ...next, pause: prev.pause, privacyPaused: prev.privacyPaused };
  }
  /* 수신 세션 이벤트 반영. 커맨드 응답에는 세션 정보가 없음 */
  function adoptHostSession(info, announce) {
    if (!S.app) { missedHostEvent = true; return; }
    syncState.sessionRev += 1;
    const prev = hostSession();
    // 늦게 온 앞 일시 중지의 소식은 그 뒤의 일시 중지를 풀린 것으로 보이게 하지 않음
    let next = info && info.state !== 'disconnected' ? { ...info, isHost: true } : null;
    if (stalePause(next, prev)) next = keepPause(next, prev);
    S.app.hostSession = next;
    if (S.app.activeSession && prev && S.app.activeSession.sessionId === prev.sessionId) S.app.activeSession = next;
    if (announce && prev && !next) TD.toast(t('{name} 연결이 끝났습니다 · 내 PC 원격 제어 종료', { name: nameById(prev.peerId, prev.peerName) }), 'info', { key: 'host-ended' });
    else if (announce && next && !prev) TD.toast(t('{name}에서 내 PC에 연결했습니다', { name: nameById(next.peerId, next.peerName) }), 'info', { key: 'host-started' });
    renderHostLive(); renderList(); TD.settings?.render?.();
  }
  /* 이 오류들은 그 자체로 무슨 일이 있었는지 말함. '하지 못했다'를 앞에 붙이면 거짓이 됨 */
  function hostCommandError(e, failed, key) {
    const code = TD.i18n.code(ipc.rawErr(e));
    // The text of this code is about switches. Here it is a resume whose pause was no longer the one on show.
    if (code === 'host.stateChanged') { TD.toast(t('그사이 공유 상태가 바뀌어 다시 시작하지 않았습니다 · 지금 표시된 상태를 확인하고 다시 누르세요'), 'err', { key }); return; }
    const whole = code === 'host.mayBeShared' || code === 'host.unchecked' || code === 'host.sessionOver';
    TD.toast((whole ? '' : failed + ' · ') + ipc.errText(e), code === 'host.sessionOver' ? 'info' : 'err', { key });
  }
  /* want = 누른 항목에 적혀 있던 동작 (그 사이 상태가 바뀌어도 반대로 하지 않음) */
  let pausePresses = 0, pendingPause = null;
  function waitingOnOldPause(hs) {
    return hs?.privacyPaused && pendingPause?.number != null
      && pendingPause.id === hs.sessionId && hs.pause === pendingPause.number;
  }
  function finishPause() {
    if (!pendingPause) return;
    clearTimeout(pendingPause.timer);
    pendingPause = null;
    HL.busy.delete('privacy');
  }
  async function setHostPrivacy(want, sessionId, pause) {
    // 일시 중지는 세션을 잠시 못 읽었어도, 다시 시작이 진행 중이어도 바로 보냄. 다시 시작은 다른 작업 중이면 버림
    if (!want && HL.busy.size) return;
    if (want) {
      if (pendingPause && !pendingPause.retry) return;
      pausePresses += 1;
      const warned = pendingPause?.warned ?? false;
      finishPause();
      // Pause targets the current host even if the session changed during the press.
      const hs = hostSession();
      const request = pendingPause = {
        id: hs?.sessionId, number: hs?.pause, unchecked: connectionUnchecked(), warned, retry: false,
      };
      request.timer = setTimeout(() => {
        if (pendingPause !== request) return;
        request.warned = true;
        request.retry = true;
        renderHostLive();
      }, 4000);
    }
    // 나중에 누른 일시 중지가 있으면 이 작업은 더 보내지 않고, 그 답도 화면에 쓰지 않음. 결과는 나중 것이 알림
    const mine = pausePresses, over = () => mine !== pausePresses;
    HL.busy.add('privacy'); renderHostLive();
    try {
      const connected = await TD.settings.withProof(async () => {
        if (over()) throw new Error('paused meanwhile');
        const answered = want ? null : unsettle('resume', sessionId);
        try { return await ipc.setHostPrivacyPaused(want, sessionId, pause); }
        catch (e) { if (answered) setTimeout(syncSessions); throw e; } // also while the PIN is asked for
        finally { answered?.(); }
      });
      // A resume that is still on its way names the pause before this one, so it cannot end this one.
      if (want && over()) return;
      if (want) {
        pendingPause.after = syncSeq;
        for (const mark of unsettled) if (mark.kind === 'resume') mark.after ??= syncSeq;
      }
      await syncSessions(want ? mine : null);
      if (over()) return;
      if (want && pendingPause) {
        // A command reply contains no session state. Keep the warning through a failed read.
        lookAgain(true);
        return;
      }
      HL.busy.delete('privacy');
      // false = 연결된 PC가 없음. 다시 읽는 사이에도 바뀔 수 있으므로 지금 보이는 상태가 맞을 때만 알림
      const hs = hostSession();
      const shown = want ? pauseOf(hs) === 'paused' : hs && !connectionUnchecked() && !hs.privacyPaused && hs.sessionId === sessionId;
      if (connected && shown) TD.toast(want ? t('상대에게 화면 공유를 일시 중지했습니다 · 입력도 받지 않습니다') : t('상대에게 화면 공유를 다시 시작했습니다'), 'ok', { key: 'host-privacy' });
    } catch (e) {
      if (over()) return;
      if (want) finishPause();
      HL.busy.delete('privacy');
      hostCommandError(e, t('화면 공유 일시 중지를 바꾸지 못했습니다'), 'host-privacy');
      syncSessions(want ? mine : null);
    }
    renderHostLive();
    if (HL.el && !HL.el.box.hidden && document.activeElement === document.body) HL.el.privacy.focus({ preventScroll: true });
  }
  /* hs = 누른 항목에 적혀 있던 세션. 그 세션이 마지막으로 확인된 세션일 때만 백엔드가 요청을 보냄 */
  async function disconnectHost(hs) {
    if (!hs || HL.busy.has('disconnect')) return;
    const done = connectionUnchecked() ? t('원격 연결을 끊었습니다') : t('{name} 연결을 끊었습니다', { name: nameById(hs.peerId, hs.peerName) });
    HL.busy.add('disconnect');
    const answered = unsettle('disconnect', hs.sessionId);
    try {
      // 이 세션이 없는 것을 백엔드가 확인함 (모르면 오류)
      try { await ipc.disconnectHostSession(hs.sessionId); } finally { answered(); }
      await syncSessions();
      HL.busy.delete('disconnect');
      TD.toast(done, 'ok', { key: 'host-ended' });
      renderHostLive();
    } catch (e) {
      HL.busy.delete('disconnect');
      hostCommandError(e, t('연결을 끊지 못했습니다'), 'host-ended');
      renderHostLive();
      syncSessions();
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
      if (TD.settings.takePrefs(next) !== next) return; // older than what is shown
      S.app.uiPreferences = next;
    }
    ipc.applyTheme(p.theme);
    if (p.language && TD.i18n.pref !== p.language) TD.i18n.setPref(p.language);
    filterUi?.sync(currentFilter());
  }
  let recoveryNotified = false;
  function showRecovery(host) {
    const r = host?.recovery;
    if (recoveryNotified || !(r?.enableHost || r?.resetPin || r?.reauthorizeDevices)) return;
    recoveryNotified = true;
    TD.toast(t('업데이트 후 원격 수신 보안 설정을 다시 확인하세요.'), 'info', {
      key: 'host-recovery', ms: 8000, action: { label: t('설정'), run: () => TD.settings.open('host') }
    });
  }
  const PREFERENCES_NOTICE = {
    damaged: '설정 파일이 손상되어 읽을 수 있는 값만 복구했습니다 · 원본은 앱 데이터 폴더에 보관했습니다',
    unreadable: '설정 파일을 읽을 수 없어 기본값으로 표시합니다 · 다시 읽을 때까지 설정을 저장하지 않습니다'
  };
  function showPreferencesNotice(notice) {
    if (PREFERENCES_NOTICE[notice]) {
      TD.toast(t(PREFERENCES_NOTICE[notice]), 'warn', { key: 'preferences-notice', ms: 12000 });
    }
  }
  /* 첫 상태를 읽는 동안 온 이벤트. 그 응답보다 새로울 수 있으므로 그리기 전에 다시 읽음 */
  let missedHostEvent = false;
  let loading = null; // the button and the timer below share one
  const load = () => loading ??= loadOnce().finally(() => { loading = null; });
  async function loadOnce() {
    const since = approvalSeq;
    try {
      let app, tries = 0;
      do { missedHostEvent = false; app = await ipc.getAppState(); } while (missedHostEvent && ++tries < 4);
      // 그사이에도 계속 바뀌면 옛 상태일 수 있으므로, 다음에 읽을 때까지 모르는 것으로 보임
      if (missedHostEvent && app.host) Object.assign(app.host, { connectionUnchecked: true, maybeConnected: !app.hostSession });
      S.app = app;
      readFailed = false;
      S.notice = null;
      checkTagAccess(S.app.tailnet);
      takePeers(S.app.tailnet);
      if (S.app.uiPreferences) applyPrefs(S.app.uiPreferences);
      showRecovery(S.app.host);
      showPreferencesNotice(S.app.preferencesNotice);
      adoptViewerSessions();
      syncApprovals(S.app.pendingApprovals || [], since);
    } catch (e) {
      S.notice = { msg: '앱 상태를 불러오지 못했습니다', tip: ipc.errText(e) };
      readFailed = true;
    }
    S.loaded = true;
    document.body.classList.remove('is-loading');
    renderAll();
    checkReceipts();
    if (S.app && missedHostEvent) syncSessions();
    // A reconnect click can arrive while the launcher is loading its peers.
    try { takeReconnect(localStorage.getItem(RECONNECT_KEY)); } catch (_) { /* Storage unavailable. */ }
  }
  /* Tailscale 이 멈추면 백엔드는 빈 목록이나 모두 오프라인인 목록을 줌 → 마지막으로 확인된 목록을 둠. 다른 계정으로 바뀌었으면 버림 */
  function takePeers(tn, paired = false) {
    const policy = peerTagPolicy(), limited = tagLimited();
    // A late refresh event can predate the most recent settings save. Reconcile that
    // event for both the launcher and settings; the native gate still authorizes each dial.
    if (tn.peerTagPolicyUnavailable) {
      tn.peers = [];
      tn.tagGroups = null;
      if (S.app?.deviceAccess) S.app.deviceAccess.remembered = [];
    } else if (limited) {
      const active = !S.notice && currentTagScope(tn, policy) && TD.peerTags.effective(policy);
      tn.peers = active ? (tn.peers || []).filter(p => p.peerId !== tn.selfPeerId && !p.keyExpired &&
        TD.peerTags.matches(active, p.tags)) : [];
    }
    const peers = tn.peers || [], of = S.listOf;
    const other = !!of && ((tn.tailnetName && of.tailnetName && tn.tailnetName !== of.tailnetName) ||
      (tn.tagDnsSuffix && of.tagDnsSuffix && tn.tagDnsSuffix !== of.tagDnsSuffix) ||
      (tn.selfPeerId && of.selfPeerId && tn.selfPeerId !== of.selfPeerId));
    if (other) clearReceipts();
    if (tn.running && !tn.stale) S.checkedAt = Date.now();
    else if (other) S.checkedAt = 0;
    // After clearing a restriction, the native cache is wider than the previous
    // filtered list. Restore its names and hidden rows without marking it current.
    else if (!limited && !tn.peerTagPolicyUnavailable && S.peers.length &&
        (!peers.length || (S.checkedAt && !(paired && tn.running && tn.stale)))) return;
    S.peers = peers;
    // A stopped CLI often reports no identity. Preserve the last known owner
    // until the next answer can disprove it and retire its pending receipts.
    const prior = other ? null : of;
    S.listOf = {
      tailnetName: tn.tailnetName || prior?.tailnetName,
      tagDnsSuffix: tn.tagDnsSuffix || prior?.tagDnsSuffix,
      selfPeerId: tn.selfPeerId || prior?.selfPeerId,
    };
  }
  let refreshSeq = 0;
  // Either a host event or the save's own read-back can win. The winner
  // must refresh both the policy and its filtered list, even after a clear.
  let tagListPending = false;
  function markTagListUnknown() {
    ++refreshSeq;
    tagListPending = true;
    applyTailnet({ ...S.app.tailnet, tagGroups: null, peerTagPolicyUnavailable: true, peers: [] });
  }
  function applyAccessList(tn, priorTags) {
    if (!tn) return;
    checkTagAccess(tn, priorTags);
    // An unchanged policy is not proof that the old list is still usable.
    const policy = peerTagPolicy();
    const lostScope = tagLimited() && currentTagScope(S.app.tailnet, policy) && !currentTagScope(tn, policy);
    if (!tagListPending && !lostScope && TD.peerTags.sameRules(priorTags, policy) &&
        !!tn.peerTagPolicyUnavailable === !!S.app.tailnet?.peerTagPolicyUnavailable) return;
    ++refreshSeq;
    tagListPending = false;
    S.notice = null;
    applyTailnet(tn, true);
  }
  async function refresh(quiet) {
    if (S.app?.tailnet?.peerTagPolicyUnavailable || tagListPending) {
      // Recovery needs one consistent pair, not a fresh list and a stale policy.
      tagListPending = true;
      await syncSessions();
      const message = tagListMessage();
      if (!quiet && message) TD.toast(t(message), 'warn', { key: 'refresh' });
      return;
    }
    const seq = ++refreshSeq;
    try {
      const tn = await ipc.refreshPeers();
      if (seq !== refreshSeq) return;
      if (S.app) S.notice = null;
      applyTailnet(tn);
      if (!quiet) {
        const message = tagListMessage();
        if (message) TD.toast(t(message), 'warn', { key: 'refresh' });
        else if (!looksOld()) TD.toast(t('목록 갱신 · {n}대', { n: S.peers.length }), 'ok', { key: 'refresh' });
      }
    } catch (e) {
      if (seq !== refreshSeq) return;
      S.notice = { msg: 'Tailscale 응답 없음', tip: ipc.errText(e, 'Tailscale 앱에서 연결을 켜 주세요.'), raw: ipc.rawErr(e) };
      if (tagLimited()) takePeers(S.app.tailnet);
      renderSelf(); renderList(); showPeersInSettings();
    }
    renderNotice();
  }
  let hostRevision = 0;
  let accessRevision = 0;
  let syncSeq = 0;
  /* Order of the state readings (syncSessions) against events and answers: the revisions say what became newer meanwhile.
   * service: the one a reading brought. accessApplied: accessRevision after a reading was taken over. */
  const syncState = { applied: 0, sessionRev: 0, viewerRev: 0, svcRev: 0, svcEventEpoch: 0, service: null, accessApplied: null };
  let serviceSyncInFlight = null;
  let serviceSyncEpoch = 0;
  let serviceSyncAppliedEpoch = 0;
  let serviceSyncTimer = null;
  function syncServiceStatus(fromHostEvent = false) {
    if (!S.app) return null;
    if (fromHostEvent || !serviceSyncInFlight) serviceSyncEpoch += 1;
    if (serviceSyncInFlight) return serviceSyncInFlight;
    clearTimeout(serviceSyncTimer);
    serviceSyncTimer = null;
    const reqEpoch = serviceSyncEpoch;
    const svcBefore = S.app.service;
    const svcRevBefore = syncState.svcRev;
    let applied = false;
    let conflict = false;
    serviceSyncInFlight = ipc.getServiceStatus()
      .then((svc) => {
        if (!svc || !S.app) return svc;
        if (serviceSyncEpoch > reqEpoch
          || syncState.svcRev !== svcRevBefore
          || S.app.service !== svcBefore) {
          conflict = true;
          return svc;
        }
        const prev = S.app.service;
        S.app.service = svc;
        if (prev?.activeSessionId !== svc.activeSessionId || receiptFailures) receiptConsoleChanged();
        syncState.svcRev += 1;
        serviceSyncAppliedEpoch = reqEpoch;
        applied = true;
        if (!prev
          || prev.runningAsSystem !== svc.runningAsSystem
          || prev.serviceRuns !== svc.serviceRuns
          || prev.activeDesktop !== svc.activeDesktop
          || prev.sasPolicyEnabled !== svc.sasPolicyEnabled) {
          TD.settings.markHostSyncNeeded?.();
          renderSelf();
          TD.settings.render();
          syncSessions();
        }
        return svc;
      })
      .catch(() => null)
      .finally(() => {
        serviceSyncInFlight = null;
        if (!S.app) return;
        if (serviceSyncEpoch > serviceSyncAppliedEpoch) {
          if (conflict) {
            serviceSyncTimer = setTimeout(() => {
              serviceSyncTimer = null;
              syncServiceStatus(false);
            }, 15);
          } else if (!applied && serviceSyncEpoch > reqEpoch) {
            syncServiceStatus(false);
          }
        }
      });
    return serviceSyncInFlight;
  }
  let shownPeers = '';
  function applyTailnet(tn, paired = false) {
    if (!tn) return;
    if (S.app) {
      const old = S.app.tailnet;
      S.app.tailnet = tn;
      if (!paired && (old?.tailnetName !== tn.tailnetName || old?.tagDnsSuffix !== tn.tagDnsSuffix || old?.selfPeerId !== tn.selfPeerId)) {
        if (S.app.deviceAccess) S.app.deviceAccess.remembered = [];
        refreshDeviceAccess();
      }
      if (!old?.running && tn.running) {
        syncSessions();
      }
    }
    takePeers(tn, paired);
    renderSelf(); renderNotice(); renderList();
    showPeersInSettings();
  }
  // 지연 시간만 바뀐 목록으로는 설정의 기기 목록을 다시 그리지 않음
  function showPeersInSettings() {
    // The settings also read the last answer itself; the list on show stays while Tailscale is stopped.
    const tn = S.app?.tailnet, of = (peers) => (peers || []).map((p) => [p.peerId, p.hostName, p.tailscaleIp, p.online]);
    const shown = JSON.stringify([looksOld(), !!tn?.running, tn?.tailnetName, tn?.tagDnsSuffix, tn?.selfPeerId,
      tn?.peerTagPolicyUnavailable, tn?.tagGroups, tn?.untaggedPeerCount, of(tn?.peers), of(S.peers)]);
    if (shown !== shownPeers) { shownPeers = shown; TD.settings.renderDevices(); }
  }
  async function retry() {
    if (!ipc.isTauri && TD.mock) TD.mock.recover();
    // 첫 불러오기가 실패했으면 PC 목록만으로는 내 PC 상태와 설정이 비어 있음 → 처음부터 다시 읽음
    if (!S.app) {
      await load();
      if (!S.app) return;
    }
    await refresh(false);
    syncServiceStatus();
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
        liveIds.add(info.peerId);
        // Never race ahead of connect()'s own connecting -> live transition (F-002).
        if (S.rows.get(info.peerId)?.phase !== 'connecting') markLive(info);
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
  const hasCap = (info, name) => !!info.capabilities?.includes(name);
  const isHostSession = (info) => !!(S.app && S.app.hostSession && info && S.app.hostSession.sessionId === info.sessionId);
  async function syncSessions(pauseRequest = null) {
    const seq = ++syncSeq;
    const rev = hostRevision;
    const sessionRev = syncState.sessionRev;
    const viewerRev = syncState.viewerRev;
    const accessRev = accessRevision;
    const svcEventEpoch = syncState.svcEventEpoch;
    const svcRev = syncState.svcRev;
    const prevService = S.app?.service;
    try {
      const app = await ipc.getAppState();
      if (pauseRequest != null && pauseRequest !== pausePresses) return;
      if (seq < syncState.applied) return;
      syncState.applied = seq;
      if (seq === syncSeq) readFailed = false;
      const canApplyService = syncState.svcEventEpoch === svcEventEpoch
        && ((S.app?.service === prevService && syncState.svcRev === svcRev)
          || (!!syncState.service && S.app?.service === syncState.service));
      const applyHost = seq === syncSeq && rev === hostRevision && !!app.host && canApplyService;
      const applyHostSession = sessionRev === syncState.sessionRev;
      const previous = hostSession();
      const stale = applyHostSession && stalePause(app.hostSession, previous);
      // The host itself was read, after the answer.
      if (applyHostSession && app.host && !app.host.connectionUnchecked) for (const mark of unsettled) if (mark.after != null && seq > mark.after) unsettled.delete(mark);
      const applyViewer = viewerRev === syncState.viewerRev;
      const curAccessRev = accessRevision;
      const priorTags = peerTagPolicy();
      const applyAccess = curAccessRev === accessRev
        || (curAccessRev === syncState.accessApplied);
      if (S.app) {
        Object.assign(S.app, {
          host: applyHost ? app.host : S.app.host,
          service: canApplyService ? (app.service || S.app.service) : S.app.service,
          hostSession: applyHostSession ? (stale ? keepPause(app.hostSession, previous) : app.hostSession) : S.app.hostSession,
          viewerSessions: applyViewer ? app.viewerSessions : S.app.viewerSessions,
          activeSession: applyHostSession ? app.activeSession : S.app.activeSession,
          deviceAccess: applyAccess ? app.deviceAccess : S.app.deviceAccess,
        });
        if (canApplyService && app.service) {
          syncState.service = app.service;
          syncState.svcRev += 1;
        }
        if (applyAccess && app.deviceAccess !== undefined) {
          accessRevision += 1;
          syncState.accessApplied = accessRevision;
        }
      } else {
        S.app = app;
        if (app.service) {
          syncState.service = app.service;
          syncState.svcRev += 1;
        }
      }
      if (applyAccess) applyAccessList(app.tailnet, priorTags);
      if (prevService?.activeSessionId !== S.app.service?.activeSessionId) receiptConsoleChanged();
      if (applyHost) TD.settings.clearHostSyncNeeded?.();
      else if (seq === syncSeq && rev === hostRevision && !!app.host && !canApplyService) {
        TD.settings.markHostSyncNeeded?.();
      }
      if (pendingPause && applyHostSession && applyHost && !connectionUnchecked() && !stale) {
        const hs = hostSession();
        if (pendingPause.unchecked && !hs) {
          pausePresses += 1;
          finishPause();
        } else if (pendingPause.after != null && seq > pendingPause.after
          && (pendingPause.id == null || pendingPause.id === hs?.sessionId) && !waitingOnOldPause(hs)) {
          finishPause();
        }
      }
      if (applyViewer) adoptViewerSessions();
      renderSelf();
      renderHostLive();
      renderList();
      TD.settings.render();
    } catch (e) {
      if (seq === syncSeq && (pauseRequest == null || pauseRequest === pausePresses)) {
        readFailed = true;
        if ((tagListPending || tagLimited()) && accessRev === accessRevision) markTagListUnknown();
        lookAgain(true);
      }
    }
  }
  function markLive(info) {
    const r = row(info.peerId);
    const same = r.sessionId === info.sessionId;
    r.phase = 'live'; r.sessionId = info.sessionId; r.stage = null;
    if (Array.isArray(info.openMonitorIds) && (info.openMonitorIds.length > 0 || !same || !r.openIds?.length)) {
      r.openIds = info.openMonitorIds.slice();
    }
    return r;
  }
  function renderAll() { renderSelf(); renderNotice(); renderHostLive(); renderList(); }

  /* ---------- #13 화면 배치 프리셋 ---------- */
  function readLastLayout(peerId) {
    const saved = TD.peerSetting(LAST_LAYOUT_KEY, peerId);
    const mode = typeof saved === 'string' ? saved : saved?.mode;
    if (!['primary', 'split', 'allWindows'].includes(mode)) return null;
    const ids = Array.isArray(saved.ids) ? [...new Set(saved.ids.filter(Number.isInteger))] : [];
    const out = { mode, ids, screens: saved.screens, inventory: saved.inventory, groups: saved.groups };
    if (Array.isArray(saved.origin) && saved.origin.length === 2 &&
        Number.isFinite(saved.origin[0]) && Number.isFinite(saved.origin[1])) out.origin = saved.origin.slice();
    if (Number.isInteger(saved.total) && saved.total > 0) out.total = saved.total;
    return out;
  }
  function presetOf(p) { const v = (prefs().peerConnectPresets || {})[p.peerId]; return PRESETS.some((x) => x.value === v) ? v : 'primary'; }
  function savePreset(p, v) {
    if (!S.app) return;
    const map = Object.assign({}, prefs().peerConnectPresets || {});
    if (map[p.peerId] === v || (!map[p.peerId] && v === 'primary')) return;
    delete map[p.peerId];
    map[p.peerId] = v;
    const keys = Object.keys(map);
    while (keys.length > 64) delete map[keys.shift()]; // state.rs 상한 64건 — 오래된 것부터
    savePrefs({ peerConnectPresets: map }, 'peer-preset', () => { /* 프리셋 저장 실패는 연결을 막지 않음 */ });
  }
  /* 연결 뒤 배치 적용: 기본 = 주 모니터 1창 · 스플릿 = 최대 4개 1창 · 모니터별 창 = 모니터마다 창 · 마지막 = 이 PC 의 마지막 배치 */
  /* 반환: 실제로 연 창 수 (0 이면 예외 · 부분 성공은 성공으로 · 모니터 0개면 대기 창 하나) */
  async function openLayout(info, preset, peerId, alive) {
    const last = preset === 'last' ? readLastLayout(peerId) : null;
    const plan = TD.layout.initial(peerId, info.monitors || [], preset, last);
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
    const replan = async () => {
      try {
        const fresh = await ipc.getSessionInfo(info.sessionId, null);
        if (!fresh || fresh.state === 'disconnected' || !alive()) return null;
        return TD.layout.initial(peerId, fresh.monitors || [], preset, last);
      } catch { return null; }
    };
    if (plan.fallback) return openDefault(plan.fallback);
    if (plan.ids.length > 1 && !hasCap(info, 'multiMonitorStream')) return openDefault('unavailable');
    if (plan.kind === 'allWindows') {
      let n = 0, error = null;
      for (const ids of plan.groups || plan.ids.map(id => [id])) {
        if (!alive()) return n;
        try {
          if (ids.length > 1) await ipc.openViewerWindow(info.sessionId, null, ids);
          else await ipc.openViewerWindow(info.sessionId, ids[0]);
          n += 1;
        }
        catch (e) {
          if (!n) return openDefault('unavailable');
          error = e;
        }
      }
      if (!n && error) return openDefault('unavailable');
      if (error) TD.toast(t('일부 모니터 창을 열지 못했습니다') + ' · ' + ipc.errText(error), 'warn', { key: 'open-partial' });
      return n;
    }
    try {
      if (plan.kind === 'split') await ipc.openViewerWindow(info.sessionId, null, plan.ids);
      else await ipc.openViewerWindow(info.sessionId, plan.ids[0] ?? null);
    } catch (error) {
      if (plan.kind === 'split') {
        const next = await replan();
        if (!alive()) return 0;
        const idsChanged = next && !next.fallback && next.kind === 'split' &&
          JSON.stringify(next.ids) !== JSON.stringify(plan.ids);
        if (next && !next.fallback && next.kind === 'split' && next.ids.length > 1 && (preset === 'split' || preset === 'last' || idsChanged)) {
          try {
            await ipc.openViewerWindow(info.sessionId, null, next.ids);
            return 1;
          } catch { /* Fall back to the default primary window without tearing down the session. */ }
        }
        return openDefault('unavailable');
      }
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
    if (renderIndex) return renderIndex.rememberedByPeer.get(p.peerId);
    return S.app?.deviceAccess?.remembered?.find((item) => item.peerId === p.peerId && item.expiresAtUnix * 1000 > Date.now());
  }
  async function refreshDeviceAccess() {
    // A concurrent event must not invalidate the save's paired read-back.
    // The newest complete session snapshot wins in either response order.
    if (tagListPending) return syncSessions();
    const rev = ++accessRevision;
    try {
      const snapshot = await ipc.getAppState();
      if (!S.app || rev !== accessRevision) return;
      const priorTags = peerTagPolicy();
      S.app.deviceAccess = snapshot.deviceAccess;
      applyAccessList(snapshot.tailnet, priorTags);
      renderList();
      TD.settings.render();
    } catch (_) {
      if (S.app && rev === accessRevision && (tagListPending || tagLimited())) markTagListUnknown();
    }
  }
  function rememberCheck(input, title, detail) {
    const label = input.id + '-title', hint = input.id + '-hint';
    input.setAttribute('aria-labelledby', label);
    input.setAttribute('aria-describedby', hint);
    return h('label', { class: 'remember-check', data: { tip: detail, tipPos: 'top' } }, [
      input, h('span', { id: label, text: title }), h('small', { id: hint, class: 'sr-only', text: detail }),
    ]);
  }
  const rememberUnavailable = () => TD.toast(t('이번에만 연결합니다. 상대 PC의 24시간 인증 유지 설정과 승인 여부를 확인하세요.'), 'info', { key: 'remember-unavailable' });
  const validExpiry = (until) => Number.isSafeInteger(until) && until * 1000 > Date.now();
  function rememberResult(peerId, expires) {
    if (validExpiry(expires)) {
      rejectedAccess.delete(peerId);
      TD.toast(t('인증을 유지합니다.') + ' · ' + TD.deviceTime(expires), 'ok', { key: 'remember-saved' });
    } else rememberUnavailable();
    refreshDeviceAccess();
  }
  // Consent belongs to a single connection attempt. Only a negotiated offer
  // after successful authentication may be exchanged for a saved grant.
  async function applyRemember(info, r, requested, alive) {
    if (!hasCap(info, 'rememberDevice')) {
      if (requested) TD.toast(t('상대 PC가 24시간 인증 유지를 지원하지 않아 이번에만 연결합니다.'), 'info', { key: 'remember-unavailable' });
      return;
    }
    if (!requested) {
      ipc.rememberDevice(info.sessionId, false).catch(() => {});
      return;
    }
    const until = await ipc.getDeviceAccess(info.sessionId);
    if (!alive()) return;
    // Only the transport can distinguish the first Winlogon frame from the
    // legacy Default in HelloAck. Register consent before IPC can emit a result.
    const deferred = until === null && (r.mode === 'unattendedPin' || r.mode === 'totpOnly');
    if (!deferred && !validExpiry(until)) {
      ipc.rememberDevice(info.sessionId, false).catch(() => {});
      rememberUnavailable();
      return;
    }
    if (deferred) r.pendingRemember = info.sessionId;
    const { state, expiresAtUnix } = await ipc.rememberDevice(info.sessionId, true);
    if (!alive() || (deferred && state === 'pendingUnlock')) return;
    r.pendingRemember = null;
    rememberResult(info.peerId, expiresAtUnix === until ? expiresAtUnix : null);
  }
  const pathText = (p) => (p.connectionKind === 'direct' ? t('직접') : p.connectionKind === 'derp' ? t('중계') : t('경로 확인 중'));
  /* 두 연결 창이 함께 쓰는 화면 배치 줄. 고르면 onPick 으로 알림 */
  function layoutRow(p, preset, onPick) {
    const segWrap = h('span', { class: 'conn-seg' });
    const render = () => {
      const last = readLastLayout(p.peerId);
      const lastLabel = last ? (PRESETS.find((y) => y.value === last.mode) || PRESETS[0]).label : null;
      const g = TD.seg(t('화면 배치'), PRESETS.map((x) => ({ value: x.value, label: t(x.label), tip: x.value === 'last' && lastLabel ? t(x.tip) + ' · ' + t(lastLabel) : t(x.tip) })), preset, (v) => {
        preset = v; onPick(v); render(); const b = segWrap.querySelector(`[data-v="${v}"]`); if (b) b.focus();
      });
      g.id = 'conn-layout-seg';
      segWrap.replaceChildren(g);
    };
    render();
    return h('div', { class: 'conn-layout' }, [h('span', { class: 'lbl', text: t('화면 배치') }), segWrap]);
  }
  /* opts.locked: 잠금 · 로그인 화면이라 승인할 사람이 없음 → [승인 팝업으로 요청]을 권하지 않음 */
  /* Which kind of sign-in this PC asked for last. It only decides which fields are shown first; never a secret. */
  const SIGN_IN_KEY = 'td.signInKind';
  const signInKind = (peerId) => ['PinAndTotp', 'TotpOnly', 'PinOnly'].find((kind) => kind === TD.peerSetting(SIGN_IN_KEY, peerId)) || null;
  const saveSignInKind = (peerId, kind) => { if (signInKind(peerId) !== kind) TD.savePeerSetting(SIGN_IN_KEY, peerId, kind || undefined); };
  const forgetPinOnly = (peerId) => { if (signInKind(peerId) === 'PinOnly') saveSignInKind(peerId, null); };
  // Refused as such: a wrong PIN is told like any other refusal. A lost connection or a time limit says nothing about the PIN.
  const pinRefused = (raw, code) => /^Connection declined/i.test(raw) || ['auth.pinUnavailable', 'auth.modeUnavailable', 'auth.noModes'].includes(code);

  /* What was typed for one attempt: the only place that holds it until it is sent. A PIN stays a little longer, because
     the PC may want an OTP as well. It is gone with a new attempt, another PC, a lock of the PC and the time limit, and
     when the PC is no longer the one it was typed for (gone from the list, another address, another account). */
  const PIN_KEEP_MS = 120000;
  let keptPin = null;
  const account = () => JSON.stringify([S.app?.tailnet?.tailnetName, S.app?.tailnet?.tagDnsSuffix, S.app?.tailnet?.selfPeerId]);
  function keepPin({ peerId, tailscaleIp }, typed) {
    keptPin?.drop();
    const until = Date.now() + PIN_KEEP_MS, own = account();
    let onDrop = null;
    const kept = {
      peerId,
      held: () => typed !== null && Date.now() < until && account() === own && !isLocked(peerId) &&
        S.peers.some((x) => x.peerId === peerId && x.tailscaleIp === tailscaleIp),
      peek: () => (kept.held() ? typed : null),
      take() { const value = kept.peek()?.pin || null; onDrop = null; kept.drop(); return value; },
      drop() {
        clearTimeout(timer);
        typed = null;
        if (keptPin === kept) keptPin = null;
        const tell = onDrop;
        onDrop = null;
        tell?.();
      },
      onDrop(fn) { onDrop = fn; },
    };
    const timer = setTimeout(() => kept.drop(), PIN_KEEP_MS);
    return keptPin = kept;
  }

  let authNext = null; // Only while the sign-in module is loading.
  /* Returns true if the window is open. Then it drops the kept PIN itself; otherwise the caller does. */
  async function openPeerAuth(p, viewOnly, preset, { kept = null, background = false, ...opts } = {}) {
    const r = row(p.peerId);
    const retry = { layout: preset, auth: opts };
    if (background && !S.peers.some(peer => peer.peerId === p.peerId && peer.online)) return false;
    // A newer connection may still need to show its status when the module
    // loads. The older choice must not block that connection's own reply.
    if (background && authNext && !authNext.background && authNext.token === S.rows.get(authNext.peerId)?.token) {
      if (authNext.peerId !== p.peerId) askLater(p, viewOnly, retry);
      return false;
    }
    if (authNext || !TD.authModals) {
      if (authNext && authNext.peerId !== p.peerId) authNext.replacedByOther = true;
      const mine = authNext = { peerId: p.peerId, background, token: r.token };
      let failure;
      try { await TD.needModule('authModals'); }
      catch (e) { failure = e; }
      const current = mine === authNext;
      if (current) authNext = null;
      const latest = S.peers.find(peer => peer.peerId === p.peerId);
      if (!latest?.online || S.rows.get(p.peerId) !== r) return false;
      p = latest;
      const canRetry = mine.token === r.token && !['connecting', 'live'].includes(r.phase);
      if (!current) {
        // The replacement may itself have been cancelled. A different PC's reply
        // still needs a way back, but never revive a superseded choice for this PC.
        if (canRetry && mine.replacedByOther && authNext?.peerId !== p.peerId &&
            (background || (!failure && TD.authModals))) askLater(p, viewOnly, retry);
        return false;
      }
      if (failure || !TD.authModals) {
        if (canRetry) retryNote(p, viewOnly, ipc.errText(failure), 'err', retry);
        return false;
      }
      if (!canRetry) {
        // Only a direct request should focus the new connection. An old
        // authentication reply must not interrupt it.
        if (!background && !TD.dialogOpen() && ['connecting', 'live'].includes(r.phase)) begin(p, viewOnly, retry);
        return false;
      }
    }
    // Never on top of something else that the user opened meanwhile, and not for a PC that is connecting or connected by now.
    if (TD.dialogOpen() || ['connecting', 'live'].includes(r.phase)) { begin(p, viewOnly, retry); return false; }
    const locked = !!(opts.locked || p.screenLocked);
    const policy = opts.policy || 'PinAndTotp';
    TD.authModals.openClientAuthDialog({
      peerName: nameOf(p),
      peerIp: p.tailscaleIp,
      path: pathText(p),
      relayed: p.connectionKind === 'derp',
      viewOnly,
      layoutRow: layoutRow(p, preset, (v) => { preset = v; }),
      policy,
      supportsTotpOtc: true,
      initialTab: opts.initialTab || 'unattended',
      allowRemember: !opts.disableRemember,
      allowApprovalPopup: !locked && !opts.noApproval,
      defaultRemember: !!opts.remember,
      keptPin: kept,
      keptNote: t(TD.i18n.CODES.totp_only_required),
      error: opts.error || '',
      t,
      onOtpOnly: opts.otpOnly ? ({ remember }) => openPeerAuth(p, viewOnly, preset, { policy: 'TotpOnly', locked, remember }) : null,
      onRequestApproval: ({ remember } = {}) => {
        savePreset(p, preset);
        connect(p, viewOnly, { mode: 'hostApprovalPopup', preset, remember: !!remember });
      },
      onSubmit: async (payload) => {
        savePreset(p, preset);
        if (payload.authKind === 'otc') {
          connect(p, viewOnly, { mode: 'oneTimeCode', oneTimeCode: payload.otc || null, preset, locked });
        } else if (payload.authKind === 'totp') {
          connect(p, viewOnly, { mode: 'totpOnly', otpCode: payload.otp || null, preset, remember: !!payload.remember, locked });
        } else if (payload.authKind === 'pinAndTotp') {
          connect(p, viewOnly, { mode: 'unattendedPin', pin: payload.pin, otpCode: payload.otp || null, preset, remember: !!payload.remember, locked });
        } else if (payload.authKind === 'pin') {
          connect(p, viewOnly, { mode: 'unattendedPin', pin: payload.pin, preset, remember: !!payload.remember, locked });
        } else throw new Error('인증에 실패했습니다');
      },
    });
    return true;
  }
  const NO_PIN = '이 PC는 잠겨 있고 무인 PIN이 없는 것으로 보입니다. 그 PC에서 잠금을 풀고 다시 연결하세요. PIN이나 1회용 코드를 알고 있으면 지금 연결할 수 있습니다.';
  /* The offer to try one PC again: only the newest, and renderList() takes it away when there is nothing left to try. */
  function retryNote(p, viewOnly, msg, tone, opts) {
    const r = row(p.peerId);
    r.retryNote?.close();
    r.retryNote = TD.toast(msg, tone, { key: 'connect-again:' + p.peerId, ms: 9000, action: { label: t('다시 시도'), run: () => retryPeer(p.peerId, viewOnly, opts) } });
  }
  function askLater(p, viewOnly, opts) {
    const answer = opts.answer || opts.auth?.error;
    retryNote(p, viewOnly, answer ? nameOf(p) + ' · ' + answer : opts.again ? nameOf(p) + ' · ' + t('열려 있는 창의 작업이 끝난 뒤 다시 연결하세요') : t('{name} 연결을 취소했습니다', { name: nameOf(p) }), 'warn', opts);
  }
  /* answer = what the other PC answered, if that and not a press is why the user is asked.
   * auth = the user was at the window of openPeerAuth: its options, to open that one again and not the first.
   * again = the user pressed [다시 시도] in a notice, which is gone with that. */
  function begin(p, viewOnly, opts = {}) {
    const { pinRequired = false, layout = null, refusal = 'auth.rememberExpired', keepSignedIn = false, auth = null, answer = auth?.error || '' } = opts;
    let { reauthenticate = false } = opts;
    if (TD.dialogOpen()) {
      // Never on top of something else that the user opened meanwhile, but not in silence either.
      if (answer || auth || opts.again) askLater(p, viewOnly, opts);
      return;
    }
    // 이미 연결된 PC: 어느 경로로 와도 살아 있는 세션을 건드리지 않고 그 창을 연다
    if (row(p.peerId).phase === 'live') { openViewer(row(p.peerId).sessionId); return; }
    // The row has its own cancel button. What is typed for a second attempt would go nowhere and drop the PIN of the first.
    if (row(p.peerId).phase === 'connecting') { row(p.peerId).busyNote = TD.toast(t('{name}에 이미 연결하는 중입니다', { name: nameOf(p) }), 'info', { key: 'connect-busy:' + p.peerId }); return; }
    // 오래된 목록: 새 연결은 이유만 알림 (모든 경로가 여기를 지남)
    if (outdated()) { TD.toast(t(OUTDATED_HINT), 'warn', { key: 'tailscale-down' }); return; }
    if (!peerStillListed(p)) return;
    // 연결 잠금: 버튼 · 더블클릭 · Enter · 팔레트 · 다시 시도 · 뷰어의 [다시 연결]이 모두 여기를 지남
    if (isLocked(p.peerId)) {
      lockedToast(p);
      return;
    }
    if (liveRows().length >= MAX_VIEWER_PCS) { TD.toast(t('동시에 최대 {n}대까지 연결할 수 있습니다', { n: MAX_VIEWER_PCS }), 'warn'); return; }
    keptPin?.drop();
    if (auth) { openPeerAuth(p, viewOnly, layout || presetOf(p), auth); return; }
    const saved = savedFor(p);
    if (needsAuthentication(saved)) reauthenticate = true;
    const needsControl = saved?.viewOnly && !viewOnly;
    const locked = !!p.screenLocked || pinRequired;
    const noPin = locked && !pinRequired && !p.unattendedReady; // pinRequired = 상대 PC가 PIN을 받는다고 답함
    let useSaved = !!saved && !locked && !reauthenticate && !needsControl;
    // A locked PC is asked for its PIN as ever, unless it takes an OTP alone and has not just asked for the PIN.
    // `kind` can be wrong by now, so the window can go back to the PIN alone.
    const lastWay = signInKind(p.peerId);
    let kind = lastWay === 'PinOnly' ? null : lastWay; // which fields besides the PIN
    if (locked && (pinRequired || kind !== 'TotpOnly')) kind = null;
    let usePin = locked || !!p.unattendedReady || !!lastWay;
    let preset = layout || presetOf(p);
    const noteId = 'pin-hint-' + p.peerId;
    const input = h('input', { class: 'field', type: 'password', attrs: { inputmode: 'numeric', autocomplete: 'off', maxlength: '12', placeholder: t('숫자 6~12자리'), 'aria-label': t('{name} 무인 PIN', { name: nameOf(p) }), 'aria-describedby': noteId } });
    const otpInput = h('input', { class: 'field', type: 'text', attrs: { inputmode: 'numeric', autocomplete: 'off', maxlength: '7', placeholder: t('2차 인증 OTP (6자리)'), 'aria-label': t('2차 인증 OTP (6자리)'), 'aria-describedby': noteId } });
    const err = h('div', { class: 'err-msg', attrs: { 'aria-live': 'polite' } });
    const note = h('span', { class: 'note', id: noteId });
    const pinBox = h('div', { class: 'conn-pin', hidden: !usePin }, [input, otpInput, note]);
    const firstField = () => (kind === 'TotpOnly' ? otpInput : input);
    const pinOnly = h('button', { class: 'btn ghost sm conn-alt-auth', id: 'conn-pin-only', type: 'button', text: t('PIN만 입력'), on: { click: () => { kind = null; otpInput.value = ''; err.textContent = ''; sync(); input.focus(); } } });
    const goBtn = h('button', { class: 'btn dlg primary', type: 'button', on: { click: () => go() } });
    const lede = h('p', { class: 'lede' });
    const remember = h('input', { type: 'checkbox', id: 'remember-viewer',
      attrs: { autocomplete: 'off' } });
    remember.checked = keepSignedIn;
    const rememberRow = rememberCheck(remember, t('24시간 인증 유지'), '');
    const sync = () => {
      const hasPrevious = !!savedBox && !savedBox.hidden && !useSaved;
      savedBox?.classList.toggle('previous', hasPrevious);
      lede.hidden = hasPrevious;
      rememberRow.hidden = useSaved;
      const hint = locked
        ? t('선택하면 상대 PC의 잠금을 풀거나 Windows에 로그인한 뒤부터 24시간 인증 유지가 시작됩니다. 상대 PC의 설정 › 원격 수신 보안에서 허용해야 합니다.')
        : usePin && kind ? t('상대 PC의 설정 › 원격 수신 보안에서 허용하면 같은 계정으로 다시 연결할 때 인증을 건너뜁니다.')
        : usePin ? t('상대 PC의 설정 › 원격 수신 보안에서 허용하면 같은 계정으로 다시 연결할 때 PIN 입력을 건너뜁니다.')
          : t('상대 PC의 설정 › 원격 수신 보안에서 허용하고 연결 승인 시에도 선택해야 합니다.');
      rememberRow.dataset.tip = hint;
      $('small', rememberRow).textContent = hint;
      pinBox.hidden = useSaved || !usePin;
      modeRow.hidden = useSaved;
      input.hidden = kind === 'TotpOnly';
      input.placeholder = t(kind ? '무인 PIN 입력' : '숫자 6~12자리');
      otpInput.hidden = !kind;
      pinOnly.hidden = useSaved || !usePin || !kind;
      note.textContent = kind === 'TotpOnly' ? t('인증 앱의 숫자 6자리 · 5회 틀리면 잠깁니다')
        : kind ? t('상대 PC에 설정된 PIN과 인증 앱의 숫자 6자리 · 5회 틀리면 잠깁니다') : t('상대 PC에 설정된 PIN · 5회 틀리면 잠깁니다');
      const way = kind === 'TotpOnly' ? 'OTP로 연결' : kind ? 'PIN + OTP로 연결' : null;
      modeRow.firstElementChild.textContent = t(way || '무인 PIN으로 연결');
      sw.setAttribute('aria-label', t(way || '무인 PIN으로 연결'));
      goBtn.textContent = useSaved ? t('연결') : usePin ? t(way || 'PIN으로 연결') : t('승인 요청');
      lede.textContent = useSaved ? t('24시간 인증 유지로 다시 인증하지 않고 연결합니다.') : locked && kind ? t('OTP가 맞으면 승인 없이 바로 연결합니다.') : noPin ? t(NO_PIN) : locked ? t(TD.i18n.CODES['auth.pinRequired']) : usePin ? t(kind === 'TotpOnly' ? 'OTP가 맞으면 승인 없이 바로 연결합니다.' : kind ? 'PIN과 OTP가 맞으면 승인 없이 바로 연결합니다.' : 'PIN이 맞으면 승인 없이 바로 연결합니다.') : t('상대 PC 앞 사용자가 30초 안에 허용하면 연결됩니다.');
    };
    const sw = TD.switchBtn(usePin, t('무인 PIN으로 연결'), (on) => { input.value = otpInput.value = ''; usePin = on; sw.setAttribute('aria-checked', String(on)); err.textContent = ''; sync(); if (on) firstField().focus(); }, { disabled: locked });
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
        TD.toast(t('이 PC의 24시간 인증 유지를 해제했습니다.'), 'ok');
      } catch (e) { err.textContent = ipc.errText(e); }
    };
    const savedDetail = h('span');
    // Never use a saved proof on a locked desktop. A fresh PIN plus explicit
    // consent can replace the previous grant after Windows sign-in.
    const savedBox = saved && !locked ? h('div', { class: 'remember-box' }, [
      savedDetail,
      h('span', { class: 'remember-actions' }, [
        useSaved ? h('button', { class: 'btn sm', type: 'button', text: t('다시 인증'), on: { click: (ev) => { useSaved = false; ev.currentTarget.hidden = true; sync(); (usePin ? firstField() : goBtn).focus(); } } }) : null,
        h('button', { class: 'btn sm', type: 'button', text: t('유지 해제'), on: { click: forget } }),
      ]),
    ]) : null;
    const updateExpiry = () => {
      if (!savedBox || savedBox.hidden) return;
      savedDetail.textContent = reauthenticate ? t(TD.i18n.CODES[refusal])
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
    const go = () => {
      if (useSaved && saved.expiresAtUnix * 1000 <= Date.now()) { updateExpiry(); return; }
      const pin = input.value.trim(), otp = otpInput.value.replace(/\s+/g, '');
      const byPin = !useSaved && usePin && kind !== 'TotpOnly', byOtp = !useSaved && usePin && !!kind;
      if (byPin && !/^\d{6,12}$/.test(pin)) { err.textContent = t('PIN은 숫자 6~12자리입니다'); input.focus(); return; }
      if (byOtp && !/^\d{6}$/.test(otp)) { err.textContent = t('6자리 OTP 코드를 입력하세요'); otpInput.focus(); return; }
      d.close('submit');
      savePreset(p, preset);
      const requested = !useSaved && remember.checked;
      connect(p, viewOnly, { mode: useSaved ? 'rememberedDevice' : byPin ? 'unattendedPin' : byOtp ? 'totpOnly' : 'hostApprovalPopup', pin: byPin ? pin : null, otpCode: byOtp ? otp : null, preset, remember: requested, locked });
    };
    for (const field of [input, otpInput]) field.addEventListener('keydown', (e) => { if (e.isComposing || e.keyCode === 229) return; if (e.key === 'Enter') go(); });
    sync();
    const altAuthBtn = h('button', {
      class: 'btn ghost sm conn-alt-auth',
      id: 'conn-alt-auth',
      type: 'button',
      text: t('OTP · 1회용 코드로 연결'),
      on: {
        click: () => {
          d.close('alt-auth');
          openPeerAuth(p, viewOnly, preset, { policy: locked && kind ? kind : 'PinAndTotp', initialTab: 'unattended', locked, remember: remember.checked, otpOnly: locked && !pinRequired });
        },
      },
    });
    const d = TD.dialog({
      onClose: () => { clearInterval(timer); input.value = otpInput.value = ''; },
      title: viewOnly ? t('{name} · 보기 전용', { name: nameOf(p) }) : t('{name} 연결', { name: nameOf(p) }), size: 'sm', class: 'connect',
      body: h('div', { class: 'dlg-b' }, [
        h('div', { class: 'conn-peer' }, [h('span', { class: 'dot ' + (p.connectionKind === 'derp' ? 'vio' : 'ok'), attrs: { 'aria-hidden': 'true' } }), h('span', { class: 'mono', text: p.tailscaleIp }), h('span', { text: '· ' + (aliasOf(p.peerId) ? p.hostName + ' · ' : '') + pathText(p) + (p.unattendedReady ? ' · ' + t('무인 PIN 설정됨') : '') })]),
        lede,
        savedBox, modeRow, pinBox,
        layoutRow(p, preset, (v) => { preset = v; }),
        h('div', { class: 'conn-alt-row' }, [pinOnly, altAuthBtn]),
        err,
      ].filter(Boolean)),
      foot: h('div', { class: 'dlg-f' }, [
        rememberRow,
        h('button', { class: 'btn dlg ghost', type: 'button', text: t('취소'), on: { click: () => d.close('cancel') } }),
        goBtn,
      ]),
      initialFocus: !useSaved && usePin ? firstField() : goBtn,
    });
  }
  function retryPeer(peerId, viewOnly, opts) {
    const latest = S.peers.find((x) => x.peerId === peerId);
    // Another account, or it was removed: nothing is typed for a PC that is not there any more.
    if (!latest) { missingPeer(); return; }
    if (unreachable(latest)) { TD.toast(t('{name} 오프라인', { name: nameOf(latest) }), 'warn'); return; }
    begin(latest, viewOnly, { ...opts, again: true });
  }
  async function connect(p, viewOnly, { pin = null, otpCode = null, oneTimeCode = null, ...opts }) {
    if (row(p.peerId).phase === 'connecting' || !peerStillListed(p)) return;
    keptPin?.drop();
    const kept = pin || otpCode || oneTimeCode ? keepPin(p, { pin, otpCode, oneTimeCode }) : null;
    const withOtp = !!otpCode;
    pin = otpCode = oneTimeCode = null;
    let handed = false; // to the window that asks for the OTP
    try { handed = await attempt(p, viewOnly, { ...opts, withOtp, kept }); } finally { if (!handed) kept?.drop(); }
  }
  async function attempt(p, viewOnly, { mode, withOtp, kept, preset, remember = false, locked }) {
    const r = row(p.peerId);
    // 단계는 tailnet://connect-stage 가 정함(onStage) — 클릭 직후는 "연결 중" (가짜 450ms 승인 대기 타이머 제거)
    Object.assign(r, { phase: 'connecting', stage: 'dial', peer: p, mode, viewOnly,preset: preset || 'primary', error: null, cancelledAt: 0, startedAt: Date.now(), deadline: null, total: APPROVAL_MS, sessionId: null, endedId: null, openIds: [], pendingRemember: null, viaApproval: false, token: (r.token || 0) + 1 });
    syncBusyTimer();
    const token = r.token;
    const again = { layout: preset, keepSignedIn: remember }; // "try again" starts with the same choices
    const alive = () => r.token === token && r.phase === 'connecting';
    const answered = mode === 'totpOnly' ? 'TotpOnly' : mode !== 'unattendedPin' ? undefined : withOtp ? 'PinAndTotp' : 'PinOnly';
    if (!ipc.isTauri && TD.mock) TD.mock.pendingWindow = window.open('about:blank', '_blank');
    renderList();
    let info = null;
    try {
      const [h264Supported, hevcSupported] = await Promise.all([
        ipc.detectH264(),
        typeof ipc.detectHevc === 'function' ? ipc.detectHevc() : false,
      ]);
      if (!alive()) return;
      let typed = kept?.peek(); // read once: what is checked here is what is sent
      if (kept && !typed) { // dropped before anything was sent
        Object.assign(r, { phase: 'idle', stage: null, error: null });
        dropPendingWindow();
        renderList();
        if (isLocked(p.peerId)) lockedToast(p);
        else retryNote(p, viewOnly, t('{name} 연결을 취소했습니다', { name: nameOf(p) }), 'warn', again);
        return;
      }
      const quality = TD.peerSetting('td.peerQuality', p.peerId);
      const handshake = ipc.connectPeer({
        peerId: p.peerId, peerIp: p.tailscaleIp, port: null, mode, pin: null, otpCode: null, oneTimeCode: null,
        ...typed, viewOnly, h264Supported, hevcSupported,
        ...(['auto', 'sharpText', 'balanced', 'lowBandwidth'].includes(quality) ? { quality } : {}),
      });
      typed = null;
      if (mode !== 'unattendedPin' || withOtp) kept?.drop(); // only a PIN alone can be asked for an OTP
      info = await handshake;
      kept?.drop();
      if (!alive()) { ipc.disconnectSession(info.sessionId).catch(() => {}); return; }
      // An approval says nothing about the PIN or the OTP: neither was sent then.
      if (answered !== undefined && !r.viaApproval) saveSignInKind(p.peerId, answered);
      else if (r.viaApproval || mode === 'hostApprovalPopup') forgetPinOnly(p.peerId); // that was the way that worked
      r.stage = 'open'; r.sessionId = info.sessionId; tickBusy();
    } catch (e) {
      const raw = ipc.rawErr(e);
      const errCode = TD.i18n.code(raw);
      if (!alive()) return;
      dropPendingWindow();
      // 지문 불일치는 백엔드 전용 코드만 (취소 · 탐색 실패 · 저장 오류를 불일치로 덮지 않음)
      if (mode === 'rememberedDevice' && errCode === 'auth.rememberExpired') {
        const rejected = savedFor(p);
        if (rejected) rejectedAccess.set(p.peerId, rejected.expiresAtUnix);
        Object.assign(r, { phase: 'idle', stage: null, error: null });
        renderList();
        if (!savedFor(p) && !TD.dialogOpen()) TD.toast(ipc.errText(e), 'warn', { key: 'remember-expired' });
        begin(p, viewOnly, { layout: r.preset, reauthenticate: true, answer: ipc.errText(e) });
        return;
      }
      if (raw === 'Peer tag not allowed' || raw === 'Peer tag policy unavailable') {
        Object.assign(r, { phase: 'idle', stage: null, error: null });
        renderList();
        TD.toast(ipc.errText(e), 'warn');
        refresh(true);
        return;
      }
      if (errCode === 'peer.outboundLocked') {
        Object.assign(r, { phase: 'idle', stage: null, error: null });
        renderList();
        lockedToast(p);
        return;
      }
      if (errCode === 'auth.pinRequired') {
        Object.assign(r, { phase: 'idle', stage: null, error: null });
        renderList();
        if (signInKind(p.peerId) === 'TotpOnly') saveSignInKind(p.peerId, null); // it takes a PIN
        begin(p, viewOnly, { pinRequired: true, layout: r.preset, keepSignedIn: remember, answer: ipc.errText(e) });
        return;
      }
      if (errCode === 'otp_required' || errCode === 'totp_only_required') {
        Object.assign(r, { phase: 'idle', stage: null, error: null });
        renderList();
        const policy = errCode === 'totp_only_required' ? 'TotpOnly' : 'PinAndTotp';
        saveSignInKind(p.peerId, policy);
        if (policy === 'TotpOnly') kept?.drop();
        return await openPeerAuth(p, viewOnly, r.preset, { background: true, policy, error: ipc.errText(e), locked, remember, kept }) && !!kept?.held();
      }
      if (errCode === 'auth.pinUnavailable') saveSignInKind(p.peerId, null);
      if (mode === 'unattendedPin' && pinRefused(raw, errCode)) forgetPinOnly(p.peerId);
      if (errCode === 'totp_unsupported' && (mode === 'totpOnly' || withOtp)) {
        // The PC takes no OTP now: start again without the stored kind.
        saveSignInKind(p.peerId, null);
        Object.assign(r, { phase: 'idle', stage: null, error: null });
        renderList();
        const answer = t('상대 PC의 인증 방식이 바뀌었습니다 · 다시 선택하세요');
        if (!TD.dialogOpen()) TD.toast(answer, 'warn', { key: 'sign-in-kind' });
        begin(p, viewOnly, { pinRequired: !!locked, layout: r.preset, keepSignedIn: remember, answer });
        return;
      }
      // It asks nobody and takes no PIN, but it does take something: an OTP alone or a one-time code. A locked PC of which that is not known yet, mostly.
      if (mode === 'hostApprovalPopup' && errCode === 'auth.modeUnavailable') {
        Object.assign(r, { phase: 'idle', stage: null, error: null });
        renderList();
        openPeerAuth(p, viewOnly, r.preset, { background: true, policy: 'TotpOnly', error: ipc.errText(e), remember, noApproval: true });
        return;
      }
      if (mode === 'oneTimeCode') again.auth = { initialTab: 'otc', locked, error: errCode === 'otc_unavailable' ? ipc.errText(e) : '' };
      const tofu = errCode === 'tofu.mismatch';
      Object.assign(r, { phase: 'failed', stage: null, error: tofu ? t('인증서 지문 불일치 · 확인 필요') : ipc.errText(e) });
      renderList(); // first: it takes "already connecting" away, so that no other notice has to go
      if (!tofu) retryNote(p, viewOnly, t('{name} 연결 실패', { name: nameOf(p) }) + ' · ' + ipc.errText(e), 'err', again);
      return;
    }
    if (mode !== 'rememberedDevice' && mode !== 'oneTimeCode') {
      try {
        const matches = info.peerId === p.peerId && info.viewOnly === viewOnly;
        await applyRemember(info, r, remember && matches, alive);
      } catch (e) {
        if (!alive()) return;
        r.pendingRemember = null;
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
      renderList();
      retryNote(p, viewOnly, msg, 'err', again);
      return;
    }
    syncState.viewerRev += 1;
    if (r.endedId === info.sessionId) {
      // 창을 여는 사이 세션이 끝남 → 끝난 연결을 '연결됨'으로 표시하지 않음 (종료 이유는 뷰어 창이 안내)
      Object.assign(r, { phase: 'idle', stage: null, sessionId: null, openIds: [] });
      renderList();
      TD.toast(t('{name} 연결 종료', { name: nameOf(p) }));
      return;
    }
    markLive(info);
    renderList();
    if (!(r.openIds && r.openIds.length)) {
      ipc.getSessionInfo(info.sessionId, null).then((fresh) => {
        if (r.phase === 'live' && r.sessionId === info.sessionId && Array.isArray(fresh?.openMonitorIds) && fresh.openMonitorIds.length) {
          r.openIds = fresh.openMonitorIds.slice();
          renderList();
        }
      }).catch(() => {});
    }
  }
  function dropPendingWindow() { if (TD.mock && TD.mock.pendingWindow) { TD.mock.pendingWindow.close(); TD.mock.pendingWindow = null; } }
  function cancel(p) {
    const r = row(p.peerId);
    const sid = r.sessionId;
    r.token = (r.token || 0) + 1;
    syncState.viewerRev += 1;
    if (keptPin?.peerId === p.peerId) keptPin.drop();
    if (authNext?.peerId === p.peerId) authNext = null;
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
    // 연결하는 사이 목록에서 사라진 PC 도 취소할 수 있어야 함 → 연결을 시작할 때의 정보로 취소
    cancel(S.peers.find((x) => x.peerId === best.id) || best.r.peer || { peerId: best.id });
    return true;
  }
  async function openViewer(sessionId) {
    try { await ipc.openViewerWindow(sessionId); } catch (e) { TD.toast(t('뷰어 창을 열 수 없습니다') + ' · ' + ipc.errText(e), 'err'); }
  }
  async function disconnect(p) {
    const r = row(p.peerId);
    // 답을 기다리는 사이 같은 PC 에 새로 연결될 수 있음 → 처음에 본 세션만 다룸
    const sid = r.sessionId;
    if (!sid || r.disconnecting?.sid === sid) return;
    const attempt = r.disconnecting = { sid };
    const ids = (r.openIds || []).slice();
    // 답이 오지 않아도 버튼이 계속 막혀 있지 않게 함. 끊겼다고 말하지는 않음
    let late = null;
    const timer = setTimeout(() => {
      if (r.disconnecting === attempt) r.disconnecting = null;
      if (r.sessionId === sid) late = TD.toast(t('{name} 연결 끊기가 끝나지 않았습니다 · 다시 시도하세요', { name: nameOf(p) }), 'warn', { key: 'disconnect:' + p.peerId, ms: 9000 });
    }, 6000);
    try {
      try { await ipc.disconnectSession(sid); } catch (e) {
        // 아직 연결되어 있을 수 있으므로 행을 그대로 둠
        if (!ipc.sessionGone(e)) {
          if (r.sessionId === sid && (!r.disconnecting || r.disconnecting === attempt)) TD.toast(t('연결을 끊지 못했습니다') + ' · ' + ipc.errText(e), 'err', { key: 'disconnect:' + p.peerId });
          return;
        }
      }
      for (const mid of ids.length ? ids : [null]) { try { await ipc.closeViewerWindow(sid, mid); } catch (e) { /* 이미 닫힘 */ } }
    } finally {
      clearTimeout(timer);
      late?.close();
      if (r.disconnecting === attempt) r.disconnecting = null;
    }
    if (r.sessionId !== sid) return; // 종료 알림이 먼저 왔거나(그때 안내함) 새로 연결됨
    syncState.viewerRev += 1;
    r.phase = 'idle'; r.sessionId = null; r.openIds = [];
    renderList();
    TD.toast(t('{name} 연결 종료', { name: nameOf(p) }), 'ok');
  }

  /* ---------- §11.4 PC 별칭 미니 시트 ---------- */
  async function saveAlias(p, next) {
    const prefs = await ipc.setPeerAlias(p.peerId, next);
    adoptPrefs(prefs);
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
        h('p', { class: 'note', id: noteId, text: t('목록, 검색, 연결 창, 뷰어 제목에 원래 이름 대신 표시됩니다. 비워 두면 원래 이름을 씁니다.') }),
        err,
      ]),
      foot: h('div', { class: 'dlg-f' }, [resetBtn, h('span', { class: 'grow' }), h('button', { class: 'btn dlg ghost', type: 'button', text: t('취소'), on: { click: () => d.close('cancel') } }), saveBtn]),
      initialFocus: input,
    });
    input.select();
  }

  /* ---------- 수신 승인 시트 (요청 발생 시에만) ---------- */
  /* 활성 · 대기 · 응답 완료 ID 를 함께 중복 제거 */
  let approvalSeq = 0;
  const approvalRev = new Map(); // requestId → 도착 순번
  function queueApproval(req) {
    if (!req?.requestId || S.answered.has(req.requestId)) return;
    const known = S.approvalReq?.requestId === req.requestId ? S.approvalReq : S.approvals.find(a => a.requestId === req.requestId);
    // Legacy snapshots only have a wall timestamp. Consult it once, never on redisplay.
    if (known && req.remainingMs == null) return;
    const remaining = req.remainingMs ?? (req.requestedAtUnix == null ? APPROVAL_MS : req.requestedAtUnix * 1000 + APPROVAL_MS - Date.now());
    const endsAt = performance.now() + (Number.isFinite(remaining) ? Math.max(0, Math.min(APPROVAL_MS, remaining)) : 0);
    if (known) {
      known.endsAt = Math.min(known.endsAt, endsAt);
      return;
    }
    S.approvals.push({ ...req, endsAt });
    approvalRev.set(req.requestId, ++approvalSeq);
    nextApproval();
  }
  /* §11.2 get_pending_approvals 스냅숏 = 진실: 사라진 요청은 닫고(만료 · 취소) 새 요청은 큐에.
     단, 스냅숏을 요청한 뒤(since 이후) 도착한 요청은 스냅숏에 없어도 사라진 것이 아님 */
  function syncApprovals(list, since) {
    if (!Array.isArray(list)) return;
    const ids = new Set(list.map((x) => x.requestId));
    for (const [id, rev] of approvalRev) {
      if (rev > since) ids.add(id);
      else if (!ids.has(id)) approvalRev.delete(id);
    }
    S.approvals = S.approvals.filter(a => {
      if (ids.has(a.requestId)) return true;
      markAnswered(a.requestId);
      return false;
    });
    if (S.approvalReq && !ids.has(S.approvalReq.requestId) && S.approvalOpen && !S.approvalReq.busy) {
      const gone = S.approvalReq;
      markAnswered(gone.requestId);
      S.approvalOpen.close('gone');
      if (gone.unsure) approvalUnsure();
      else TD.toast(t('{name} 연결 요청이 만료되었거나 취소되었습니다', { name: nameById(gone.peerId, gone.peerName) }), 'warn', { key: 'approval-gone' });
    }
    list.forEach(queueApproval);
  }
  let resyncAt = 0, readingApprovals = false;
  async function resyncApprovals() {
    const now = performance.now();
    if (!S.loaded || unloaded || readingApprovals || now - resyncAt < 400) return;
    resyncAt = now;
    readingApprovals = true;
    const since = approvalSeq;
    try { syncApprovals(await ipc.getPendingApprovals(), since); } catch (e) { /* 구버전 백엔드: 이벤트에만 의존 */ }
    finally { readingApprovals = false; }
  }
  /* 요청은 30초면 사라지므로 최근에 답한 것만 기억하면 됨 */
  const ANSWERED_MAX = 64;
  function markAnswered(id) {
    S.answered.delete(id);
    S.answered.add(id);
    while (S.answered.size > ANSWERED_MAX) S.answered.delete(S.answered.values().next().value);
  }
  /* An answer was sent and nobody confirmed it: the PC may be connected. From then on `req.unsure` is set, and an end of the
   * request is no proof that it expired or was refused. A refusal with a reason of its own, such as the settings lock, is an answer. */
  const approvalUnsure = () => TD.toast(t(TD.i18n.CODES['host.approvalGone']), 'warn', { key: 'approval-gone' });
  // Nobody knows whether the answer arrived. If it did not, the request is still open and takes another one.
  const ANSWER_UNSURE = '응답이 전달되었는지 확인하지 못했습니다 · 요청이 아직 남아 있을 수 있으니 다시 응답하세요';
  const isUnsure = (e) => [null, 'service.unavailable', 'host.unchecked', 'host.approvalGone'].includes(TD.i18n.code(ipc.rawErr(e)) || null);
  // The app looked at the waiting requests after such an answer, and this one was gone: nothing is left to answer.
  const isGone = (e) => TD.i18n.code(ipc.rawErr(e)) === 'host.approvalGone';
  function nextApproval() {
    if (S.approvalOpen || !S.approvals.length) return;
    const req = S.approvals.shift();
    const left = () => Math.max(0, req.endsAt - performance.now());
    if (left() <= 500) { markAnswered(req.requestId); nextApproval(); return; }
    // 오클릭 방지: 처음에는 1.5초. 다시 뜬 요청은 남은 잠금만 이어 가되, 창이 나타난 순간의 클릭을 막을 만큼(0.5초)은 잠금.
    // 만료가 가까우면 처음이든 다시 뜬 것이든 남은 시간의 절반까지만 잠가 답할 시간을 남김
    const shownBefore = req.allowAt != null;
    req.allowAt ??= performance.now() + 1500;
    const guardMs = Math.min(left() / 2, Math.max(req.allowAt - performance.now(), shownBefore ? 500 : 0));
    const who = nameById(req.peerId, req.peerName);
    const cd = h('span', { class: 'countdown mono', text: mmss(left()) });
    const remember = req.canRemember ? h('input', { type: 'checkbox', id: 'remember-host', attrs: { autocomplete: 'off' } }) : null;
    const err = h('p', { class: 'err-msg', attrs: { role: 'alert' } });
    let answered = false;
    req.busy = false; // an answer is on its way. It belongs to this request, never to the one that is shown next
    // 응답이 실제로 전달된 뒤에만 닫는다. 실패하면 요청이 살아 있는 동안 다시 답할 수 있다.
    const answer = async (allow) => {
      if (answered || req.busy || S.approvalReq !== req || left() <= 0) return;
      const permitRemember = allow && !!remember?.checked;
      req.busy = true;
      err.textContent = '';
      allowBtn.disabled = denyBtn.disabled = true;
      try {
        const ok = await ipc.respondApproval(req.requestId, allow, permitRemember);
        answered = true;
        markAnswered(req.requestId);
        clearInterval(timer);
        if (S.approvalOpen === d) d.close('answer');
        if (permitRemember && ok) refreshDeviceAccess();
        // false = 누락 · 중복 · 만료 · 취소 → "허용됨"으로 오해하지 않게
        if (ok === false) over();
        else TD.toast(permitRemember ? t('{name} 연결 허용 · 상대도 선택해야 인증이 유지됩니다.', { name: who }) : allow ? t('{name} 연결 허용 (이번 1회)', { name: who }) : t('{name} 연결 거부', { name: who }), allow ? 'ok' : 'info');
      } catch (e) {
        const unsure = isUnsure(e);
        if (unsure) req.unsure = true;
        if (S.approvalOpen !== d) { if (unsure && permitRemember) refreshDeviceAccess(); if (unsure) approvalUnsure(); else TD.toast(ipc.errText(e), 'err'); if (!isGone(e)) ipc.respondApproval(req.requestId, false).catch(() => {}); return; }
        if (isGone(e)) { d.close('gone'); approvalUnsure(); if (permitRemember) refreshDeviceAccess(); return; }
        // 설정 잠금 때문에 거절된 때만 "한 번만 허용"이 바로 통한다
        err.textContent = unsure ? t(ANSWER_UNSURE)
          : permitRemember && /^\[td:settings\./.test(ipc.rawErr(e)) ? t('{reason} · 24시간 유지 없이 [이번 한 번만 허용]은 바로 할 수 있습니다', { reason: ipc.errText(e) }) : ipc.errText(e);
        if (permitRemember) { remember.checked = false; remember.dispatchEvent(new Event('change')); }
        denyBtn.disabled = false;
        allowBtn.disabled = guarded;
        denyBtn.focus();
      } finally { req.busy = false; }
    };
    const over = () => {
      if (req.unsure) approvalUnsure(); else TD.toast(t('이미 만료되었거나 취소된 요청입니다'), 'warn', { key: 'approval-gone' });
      resyncApprovals();
    };
    // Esc · X 로 닫은 거부: 상대에게 전달된 뒤에만 '연결 거부'로 알리고, 실패하면 다시 보낼 수 있게 함
    const deny = async () => {
      try {
        const ok = await ipc.respondApproval(req.requestId, false);
        if (ok === false) over();
        else TD.toast(t('{name} 연결 거부', { name: who }));
      } catch (e) {
        const again = req.unsure;
        if (isUnsure(e)) req.unsure = true;
        if (isGone(e)) { approvalUnsure(); return; }
        if (isUnsure(e) && (again || TD.i18n.code(ipc.rawErr(e)))) {
          TD.toast(t(ANSWER_UNSURE), 'warn', { key: 'deny-fail:' + req.requestId, action: { label: t('다시 시도'), run: deny } });
          return;
        }
        TD.toast(t('{name}에게 거부를 전달하지 못했습니다', { name: who }) + ' · ' + ipc.errText(e), 'err', { key: 'deny-fail:' + req.requestId, action: { label: t('다시 시도'), run: deny } });
      }
    };
    const denyBtn = h('button', { class: 'btn dlg ghost', type: 'button', text: t('거부'), attrs: { 'data-autofocus': '' }, on: { click: () => answer(false) } });
    const kv = (label, value, mono) => h('div', { class: 'kv' }, [h('span', { class: 'lbl', text: label }), h('span', { class: 'val' }, [value instanceof Node ? value : h('span', { class: (mono ? 'mono ' : '') + 'val-text ell', text: value })])]);
    // 오클릭 방지 — "허용"은 guardMs 동안 비활성(기본 포커스는 "거부")
    const allowBtn = h('button', { class: 'btn dlg primary', type: 'button', text: remember || req.viewOnly ? t('이번 한 번만 허용') : t('원격 제어 허용'), disabled: true, on: { click: () => answer(true) } });
    const scope = h('span', { class: 'approval-scope', text: TD.deviceScope(req.viewOnly) });
    remember?.addEventListener('change', () => {
      allowBtn.textContent = remember.checked ? t('24시간 허용') : t('이번 한 번만 허용');
    });
    let guarded = true;
    setTimeout(() => { guarded = false; if (allowBtn.isConnected && !req.busy) allowBtn.disabled = false; }, guardMs);
    const d = TD.dialog({
      class: 'approval', size: 'sm', role: 'alertdialog', noBackdropClose: true, independent: true,
      title: t('원격 연결 요청'), closeLabel: t('거부하고 닫기'), closeTip: t('거부 · Esc'),
      body: h('div', { class: 'dlg-b' }, [
        h('p', { class: 'lede', text: req.viewOnly ? t('같은 테일넷의 PC가 화면 보기를 요청했습니다. 제어하려면 새 승인이 필요합니다.')
          : remember ? t('같은 테일넷의 PC가 이 PC에 연결하려고 합니다.') : t('같은 테일넷의 PC가 이 PC 화면을 보거나 제어하려고 합니다. 허용은 이번 1회만 적용됩니다.') }),
        kv(t('요청 PC'), who !== TD.safeDisplay(req.peerName) ? who + ' · ' + TD.safeDisplay(req.peerName) : TD.safeDisplay(req.peerName)), kv('Tailscale IP', req.peerIp, true), kv(t('남은 시간'), cd),
        kv(t('허용 범위'), scope),
        req.viewOnly ? null : h('p', { class: 'note scope-note', text: t('화면을 보고 키보드·마우스로 조작하며 클립보드와 파일을 주고받을 수 있습니다.') }),
        remember
          ? rememberCheck(remember, t('24시간 인증 유지 허용'), t('상대도 선택하면 {scope} 권한으로 다시 인증 없이 연결할 수 있습니다.', { scope: TD.deviceScope(req.viewOnly) }))
          : h('p', { class: 'note remember-hint', text: S.app?.deviceAccess?.host?.enabled === false
            ? t('24시간 인증 유지는 설정 › 원격 수신 보안에서 허용할 수 있습니다.')
            : t('이 요청에는 24시간 인증 유지를 사용할 수 없습니다.') }),
        guardMs > 500 ? h('p', { class: 'guard', text: t('잘못 누르지 않도록 [허용]은 1.5초 뒤에 눌립니다.') }) : null,
        err,
      ]),
      foot: h('div', { class: 'dlg-f' }, [
        denyBtn,
        allowBtn,
      ]),
      onClose: (why) => {
        clearInterval(timer);
        S.approvalOpen = null; S.approvalReq = null;
        // 사용자가 답한 것이 아니라 다른 작업이 창을 비움 → 거부하지 않고 다시 띄움
        if (why === 'requeue' && !answered && !req.busy) { S.approvals.unshift(req); setTimeout(nextApproval, 150); return; }
        markAnswered(req.requestId);
        if (!answered && !req.busy && why !== 'timeout' && why !== 'gone') { answered = true; deny(); }
        setTimeout(nextApproval, 150);
      },
    });
    S.approvalOpen = d; S.approvalReq = req;
    const timer = setInterval(() => {
      const l = left();
      cd.textContent = mmss(l);
      // Cancellation has no push event. Reconcile only while a prompt is awaiting an answer.
      if (!req.busy && l > 0 && performance.now() - resyncAt >= 1000) resyncApprovals();
      const lost = req.busy && performance.now() > req.endsAt + 10000; // the reply does not come any more, and the window must not stay
      if (lost) req.unsure = true;
      if (l <= 0 && (!req.busy || lost)) { clearInterval(timer); answered = true; d.close('timeout'); if (req.unsure) approvalUnsure(); else TD.toast(t('응답 시간 초과 · 자동 거부'), 'warn'); }
    }, 500);
  }

  /* ---------- 받는 파일 칩: 글래스 알약 · 완료 8초 뒤 자동 제거 · 3개 초과 시 완료부터 정리 ---------- */
  const RX = new Map(); // transferId → { el, kind, at, t }
  const RX_DISMISSED = new Map(); // Opaque keys and ACK state only, never names.
  const RX_DISMISSED_MAX = 64;
  const RX_READ_MS = 8000;
  const RX_LIMIT = 3;
  let rxBox = null;
  const { fmtSize } = TD;
  const rxKind = (st) => (st === 'done' || st === 'completed' ? 'done' : st === 'failed' ? 'failed' : st === 'cancelled' ? 'cancelled' : 'active');
  function removeRx(id) {
    const rec = RX.get(id);
    if (!rec) return;
    clearTimeout(rec.t);
    RX.delete(id);
    rec.el.remove();
  }
  function dropRx(id, displayed = true) {
    removeRx(id);
    const item = receipts.get(id);
    if (item) {
      clearTimeout(item.holdTimer);
      receipts.delete(id);
      if (!receipts.size) {
        ++receiptRev;
        ++receiptBatch;
        clearTimeout(receiptTimer);
        receiptsHidden = false;
        receiptFailures = 0;
        uncertainReads = 0;
      }
    }
    RX_DISMISSED.set(id, displayed && item?.ack);
    if (RX_DISMISSED.size > RX_DISMISSED_MAX) RX_DISMISSED.delete(RX_DISMISSED.keys().next().value);
  }
  function evictRx() {
    if (RX.size <= RX_LIMIT) return;
    const shown = Array.from(RX.entries());
    const order = ['done', 'cancelled', 'failed', 'active'];
    shown.sort((a, b) => order.indexOf(a[1].kind) - order.indexOf(b[1].kind) || a[1].at - b[1].at);
    for (const [id] of shown.slice(0, shown.length - RX_LIMIT)) {
      if (receipts.has(id)) removeRx(id); // Displaced, not dismissed.
      else dropRx(id);
    }
  }

  // Only this page and the recipient-scoped worker keep a temporary copy.
  // A finished download outlives its sender, but not a change of recipient.
  const receipts = new Map();
  const RECEIPT_LIMIT = 16;
  const RECEIPT_LIFETIME = 5 * 60000;
  const RECEIPT_PROBE_MS = 1000;
  const RECEIPT_FAILURES = 3;
  const knownConsole = (id) => Number.isInteger(id) && id > 0 && id < 0xffffffff;
  function receiptConsole(status = S.app?.service) {
    // The local fallback also has a console ID, but did not hear from the service.
    if (status?.runningAsSystem !== true || status.serviceRuns !== true) return;
    if (knownConsole(status.activeSessionId)) return status.activeSessionId;
  }
  let receiptTimer = 0, receiptRev = 0, receiptBatch = 0, receiptFailures = 0, uncertainReads = 0;
  let receiptsHidden = false, probingReceipts = false, localFallback = false;
  function clearReceipts() {
    for (const key of receipts.keys()) dropRx(key, false);
  }
  function receiptConsoleChanged() {
    const id = receiptConsole();
    if (id == null) return;
    for (const [key, item] of receipts) {
      if (item.consoleId != null && item.consoleId !== id) dropRx(key, false);
    }
    receiptFailures = 0;
    checkReceipts();
  }
  function receiptShown(p, ack) {
    // Retry a missed ACK on redelivery, even after dismissal. Do not start
    // another one while the first promise is still outstanding.
    if (ack.sent) return;
    ack.sent = true;
    ipc.acknowledgeServiceReceipt(p.transferId).catch(() => { ack.sent = false; });
  }
  function expireReceipt(key) {
    const item = receipts.get(key);
    if (!item) return;
    const left = Math.max(item.expires, RX.has(key) ? item.until : 0) - performance.now();
    if (left > 0) item.holdTimer = setTimeout(() => expireReceipt(key), left);
    else dropRx(key, false);
  }
  function queueReceipt(key, p) {
    if (p.consoleSessionId != null && !knownConsole(p.consoleSessionId)) return;
    const age = Number.isFinite(p.issuedAtUnixMs) ? Math.max(0, Date.now() - p.issuedAtUnixMs) : 0;
    const remaining = Math.min(RECEIPT_LIFETIME, p.remainingMs ?? RECEIPT_LIFETIME);
    const left = remaining - age;
    // A forward clock correction also looks like a late dispatch. Ignore this
    // sample, not the ID: a fresh poll still carries the worker's uptime limit.
    if (!(left > 0)) return;
    const item = receipts.get(key);
    if (item) {
      // Once accepted, use monotonic time only; retries cannot renew the lease.
      const expires = performance.now() + remaining;
      if (expires < item.expires) {
        item.expires = expires;
        clearTimeout(item.holdTimer);
        expireReceipt(key);
      }
      // Once retries stop, an authenticated fresh poll for the same console
      // can wake the queue without another status request or warning.
      if (receiptFailures >= RECEIPT_FAILURES && !localFallback && knownConsole(p.consoleSessionId)
          && p.consoleSessionId === receiptConsole() && p.consoleSessionId === item.consoleId
          && Number.isFinite(p.issuedAtUnixMs)
          && Math.abs(Date.now() - p.issuedAtUnixMs) < RECEIPT_PROBE_MS) {
        receiptFailures = 0;
        receiptsHidden = false;
      } else if (item.ack.sent || item.needsAck) return;
      item.needsAck = true;
    } else {
      // The three reading slots stay reserved during a hide. They do not
      // consume space in the worker's separate 16-notice waiting queue.
      if (receipts.size >= RECEIPT_LIMIT) {
        let oldest, waiting = 0;
        for (const [id, queued] of receipts) {
          if (queued.until != null) continue;
          oldest ??= id;
          if (++waiting === RECEIPT_LIMIT) { dropRx(oldest, false); break; }
        }
      }
      receipts.set(key, {
        p, expires: performance.now() + left, consoleId: p.consoleSessionId ?? receiptConsole(),
        ack: { sent: false }, needsAck: true, holdTimer: setTimeout(() => expireReceipt(key), left),
      });
    }
    if (!probingReceipts) checkReceipts();
  }
  function showReceipts(visible, consoleId = receiptConsole()) {
    clearTimeout(receiptTimer);
    receiptsHidden = !visible;
    const tick = performance.now();
    let delay = visible ? RECEIPT_PROBE_MS : 5000;
    for (const [key, item] of receipts) {
      item.consoleId ??= consoleId;
      // Give a card shown just before expiry its full final reading interval.
      const reading = visible && RX.has(key) && (tick >= item.expires || tick - item.last <= 2 * RECEIPT_PROBE_MS);
      if ((consoleId != null && item.consoleId !== consoleId) || (!reading && tick >= item.expires)) {
        dropRx(key, false);
        continue;
      }
      if (!visible) {
        removeRx(key);
        continue;
      }
      if (!reading) {
        if (!RX.has(key)) {
          if (RX.size >= RX_LIMIT) continue;
          renderRx(key, item.p, 'done', true);
        }
        // A suspended WebView can miss the entire hide/show transition.
        item.until = tick + RX_READ_MS;
      } else if (tick >= item.until) {
        dropRx(key);
        continue;
      }
      item.last = tick;
      delay = Math.min(delay, item.until - tick);
      if (item.needsAck) {
        item.needsAck = false;
        receiptShown(item.p, item.ack);
      }
    }
    if (receipts.size && receiptFailures < RECEIPT_FAILURES && uncertainReads < RECEIPT_FAILURES) {
      receiptTimer = setTimeout(checkReceipts, delay);
    }
  }
  async function checkReceipts() {
    if (unloaded || !receipts.size) return;
    ++receiptRev;
    clearTimeout(receiptTimer);
    if (!S.loaded || document.hidden) return showReceipts(false);
    if (probingReceipts || receiptFailures >= RECEIPT_FAILURES) return;
    const batch = receiptBatch;
    probingReceipts = true;
    // WebView2 can report a visible document in a hidden or minimized HWND.
    // Only the window sample has a freshness limit. A service reconnect can
    // take seconds: share that read, then sample the window again afterwards.
    let rev;
    const readable = async () => {
      rev = receiptRev;
      const started = performance.now();
      const [visible, minimized] = await Promise.all([ipc.win.isVisible(), ipc.win.isMinimized()]);
      if (document.hidden) return false;
      if (rev !== receiptRev || performance.now() - started >= RECEIPT_PROBE_MS) return;
      if (visible === false || minimized === true) return false;
      if (visible === true && minimized === false) return true;
    };
    let shown, consoleId;
    try {
      shown = await readable();
      if (shown && (receiptsHidden || receiptConsole() == null)) {
        const status = await syncServiceStatus();
        // A status superseded by a newer host event was not adopted.
        consoleId = status && status === S.app?.service ? receiptConsole() : undefined;
        if (consoleId == null) {
          // A local fallback has already reported service unavailability.
          // Wait for a service update or a real resume instead of warning again.
          localFallback = status != null && receiptConsole(status) == null;
          receiptFailures = localFallback ? RECEIPT_FAILURES : receiptFailures + 1;
          shown = false;
        } else {
          shown = batch === receiptBatch && await readable();
        }
      }
    } catch {
      shown = undefined;
    } finally {
      probingReceipts = false;
    }
    if (batch !== receiptBatch || rev !== receiptRev) return checkReceipts();
    // An old or failed sample is neither proof of a hide nor permission to
    // display/acknowledge more names. Leave the current cards undisturbed.
    if (shown == null) {
      if (++uncertainReads < RECEIPT_FAILURES) {
        receiptTimer = setTimeout(checkReceipts, RECEIPT_PROBE_MS);
      } else {
        // Stop querying. Finish the current interval without leaving names
        // on screen for the whole retention window or treating them as read.
        let until = performance.now();
        for (const [key, item] of receipts) if (RX.has(key)) until = Math.max(until, item.until);
        receiptTimer = setTimeout(() => showReceipts(false), until - performance.now());
      }
      return;
    }
    uncertainReads = 0;
    if (shown) receiptFailures = 0;
    showReceipts(shown, consoleId);
  }
  function upsertRx(p) {
    if (unloaded || p?.isHost !== true || p.direction !== 'receive' || !p.transferId) return;
    if (typeof p.fileName !== 'string' || !p.fileName.trim()) return;
    const kind = rxKind(p.state);
    const service = p.serviceReceipt === true;
    if (service && kind !== 'done') return;
    // App transfer IDs can match any service receipt ID, even after dismissal.
    const key = (service ? 'service:' : 'app:') + p.transferId;
    if (RX_DISMISSED.has(key)) {
      const ack = RX_DISMISSED.get(key);
      if (ack) receiptShown(p, ack);
      return;
    }
    if (service) return queueReceipt(key, p);
    renderRx(key, p, kind, false);
  }
  function renderRx(key, p, kind, service) {
    let rec = RX.get(key);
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
      RX.set(key, rec);
      rxBox.prepend(rec.el);
    }
    // 진행 틱은 글자 · 막대만 제자리 갱신 → [취소] 누르는 도중 버튼이 바뀌지 않음
    if (rec.kind === 'active' && kind === 'active') {
      TD.transferProgress.paint(rec.el.querySelector('.rx-meta'), rec.el.querySelector('.fbar'),
        p.fileName, p.state, p.bytesSent, p.totalBytes, p.bytesPerSec);
      return;
    }
    clearTimeout(rec.t);
    rec.t = 0;
    rec.kind = kind;
    const x = kind === 'active' ? null : TD.ib('close', t('닫기'), () => dropRx(key), { tip: t('닫기') });
    const size = fmtSize(p.totalBytes);
    const name = (nm) => h('span', { class: 'rx-name ell', text: nm, attrs: { 'data-tip': Number.isFinite(p.totalBytes) && p.totalBytes >= 0 ? `${nm} · ${size}` : nm } });
    let kids;
    if (kind === 'active') {
      const meta = h('span', { class: 'rx-meta' }), bar = h('progress', { class: 'fbar', attrs: { max: '100' } });
      TD.transferProgress.paint(meta, bar, p.fileName, p.state, p.bytesSent, p.totalBytes, p.bytesPerSec);
      kids = [TD.icon('download', true), name(p.fileName), meta,
        h('button', { class: 'btn ghost sm', type: 'button', text: t('취소'), attrs: { 'aria-label': t('{file} 받기 취소', { file: p.fileName }) }, on: { click: () => ipc.cancelFileTransfer(p.transferId).catch((e) => TD.toast(ipc.errText(e), 'err')) } }),
        bar];
    } else if (kind === 'done') {
      const received = `${size} · ${t('받음')}`;
      kids = [TD.icon('check', true), name(p.savedName || p.fileName), h('span', { class: 'rx-meta', text: p.error ? `${received} · ${ipc.errText(p.error)}` : received })];
      if (!service) kids.push(h('button', { class: 'btn ghost sm', type: 'button', text: t('폴더 열기'), on: { click: () => ipc.openTransferFolder(p.transferId).catch((e) => TD.toast(t('폴더를 열 수 없습니다') + ' · ' + ipc.errText(e), 'err', { key: 'rx-open', action: { label: t('받은 파일 폴더'), run: () => ipc.openDownloadsFolder().catch((e2) => TD.toast(ipc.errText(e2), 'err')) } })) } }));
      kids.push(x);
      if (!service) rec.t = setTimeout(() => dropRx(key), RX_READ_MS);
    } else {
      if (kind === 'failed') Object.assign(rec, { session: p.sessionId, name: p.fileName, error: p.error });
      kids = [TD.icon('warn', true), name(p.fileName), h('span', { class: 'rx-meta', text: kind === 'failed' ? t('실패') + (p.error ? ' · ' + ipc.errText(p.error, '파일 전송이 중단되었습니다 · 다시 시도하세요') : '') : t('취소됨') }), x];
      rec.t = setTimeout(() => dropRx(key), RX_READ_MS);
    }
    rec.el.className = 'rxchip ' + kind + (kind === 'done' && p.error ? ' noted' : '');
    rec.el.replaceChildren(...kids);
    evictRx();
  }

  /* ---------- TOFU 지문 불일치 시트 ---------- */
  function fpBlock(label, fp, other, tone) {
    const a = TD.fpGroups(fp), b = TD.fpGroups(other);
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
      class: 'tofu', size: 'md', role: 'alertdialog', noBackdropClose: true, independent: true,
      title: t('인증서 지문이 바뀌었습니다'), closeLabel: t('취소'), closeTip: t('취소 · Esc'), closeReason: 'cancel',
      body: h('div', { class: 'dlg-b' }, [
        h('div', { class: 'tofu-pc' }, [TD.icon('warn'), h('strong', { class: 'ell', text: m.peerName || m.peerId }), h('span', { class: 'mono muted', text: m.peerIp || '' })]),
        h('p', { class: 'lede', text: t('처음 연결할 때 저장한 지문과 다릅니다. 상대 PC에서 TailnetDesk를 다시 설치하거나, 인증서를 새로 만들거나, Windows 서비스를 켜거나 끄지 않았다면 연결하지 마세요.') }),
        h('div', { class: 'fp-grid' }, [fpBlock(t('저장된 지문'), m.expectedFingerprint, m.actualFingerprint, 'old'), fpBlock(t('새 지문 · 달라진 부분 밑줄'), m.actualFingerprint, m.expectedFingerprint, 'new')]),
        h('p', { class: 'guard', text: t('상대 PC의 설정 › 원격 수신 보안 › 이 PC 보안 지문과 직접 비교하세요. [새 지문 신뢰]는 1.5초 뒤에 눌립니다.') }),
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
      .map((p) => ({ label: nameOf(p), sub: (isHidden(p, ids) ? t('숨김') + ' · ' : '') + (isLocked(p.peerId) ? t('연결 잠금') + ' · ' : '') + (aliasOf(p.peerId) ? p.hostName + ' · ' : '') + p.tailscaleIp + ' · ' + (p.dnsName || p.os), dot: dotTone(p), badge: pathEl(p), run: (shift) => (unreachable(p) ? TD.toast(t('{name} 오프라인', { name: nameOf(p) }), 'warn') : begin(p, shift)) }));
    const cmds = [
      { icon: 'shield', label: t('설정 · 원격 수신 보안'), sub: t('원격 허용 · 24시간 인증 유지 · 무인 PIN · 방화벽'), run: () => TD.settings.open('host') },
      { icon: 'monitor', label: t('설정 · 기기 관리'), sub: t('기본 수신 정책 · PC별 접근 · 24시간 인증 유지 기기'), run: () => TD.settings.open('devices') },
      { icon: 'history', label: t('설정 · 보안 기록'), sub: t('접속 이력 · 실패 알림 · 진단 요약'), run: () => TD.settings.open('security') },
      { icon: 'settings', label: t('설정 · 시스템 · VDD'), sub: t('TailnetDeskSvc · Ctrl+Alt+Del 정책 · 가상 모니터'), run: () => TD.settings.open('system') },
      { icon: 'globe', label: t('설정 · 화면 · 언어'), sub: t('테마 · 언어 · 기본 화질 · 클립보드 · 트레이'), run: () => TD.settings.open('display') },
      { icon: 'info', label: t('설정 · 정보'), sub: t('버전 · GPL-3.0 · 소스 코드'), run: () => TD.settings.open('about') },
      { icon: 'help', label: t('도움말'), sub: t('첫 연결 · 상태 아이콘 · 단축키'), run: () => TD.guide.openSheet() },
      { icon: 'retry', label: t('목록 새로고침'), sub: 'tailscale status', run: () => retry() },
      { icon: 'activity', label: t('온라인 PC만 보기'), sub: t('오프라인 PC가 켜지면 자동으로 목록에 다시 표시됩니다'), run: () => saveFilter(Object.assign({}, currentFilter(), { onlineOnly: !currentFilter().onlineOnly })) },
    ];
    const hs = hostSession();
    const unchecked = connectionUnchecked();
    if (hs || unchecked) {
      const sub = unchecked ? t('연결 상태를 확인할 수 없음') : t('내 PC에 연결 중') + ' · ' + nameById(hs.peerId, hs.peerName);
      const pause = pauseOf(hs) !== 'paused', number = hs?.pause; // hs may go on changing
      cmds.unshift({ icon: pause ? 'eye-off' : 'play', label: pause ? t('화면 공유 일시 중지') : t('화면 공유 다시 시작'), sub, run: () => setHostPrivacy(pause, hs?.sessionId, number) });
      if (hs) cmds.splice(1, 0, { icon: 'disconnect', label: unchecked ? t('원격 연결 끊기') : t('내 PC 연결 끊기'), sub, run: () => disconnectHost(hs) });
    }
    if (!ipc.isTauri && TD.mock) {
      cmds.push({ icon: 'play', label: t('미리보기 · 내 PC 연결 시뮬레이션'), sub: 'tailnet://session-state (isHost)', run: () => TD.mock.simulateHost() });
      cmds.push({ icon: 'play', label: t('미리보기 · 수신 요청 시뮬레이션'), sub: 'tailnet://approval-requested', run: () => TD.mock.simulateApproval() });
      cmds.push({ icon: 'play', label: t('미리보기 · 지문 불일치 시뮬레이션'), sub: 'tailnet://tofu-mismatch', run: () => TD.mock.simulateTofu() });
      cmds.push({ icon: 'play', label: t('미리보기 · 파일 받기 시뮬레이션'), sub: 'tailnet://file-progress (receive)', run: () => TD.mock.simulateReceive() });
      cmds.push({ icon: 'play', label: t('미리보기 · 원격 허용 중단 시뮬레이션'), sub: 'tailnet://host-state-changed', run: () => TD.mock.simulateHostStop() });
    }
    const fc = cmds.filter((c) => !qq || (c.label + ' ' + c.sub).toLowerCase().includes(qq));
    return [{ name: 'PC', items: pcs, limit: 30 }, { name: t('명령'), items: fc }];
  }

  const unsubs = [];
  let unloaded = false;
  function trackUnsub(promise, failed) {
    return Promise.resolve(promise).then((off) => {
      if (typeof off !== 'function') return null;
      if (unloaded) { try { off(); } catch { /* ignore */ } return null; }
      unsubs.push(off);
      return off;
    }).catch(() => { failed?.(); return null; });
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
    $('#win-min').addEventListener('click', () => ipc.win.minimize().then(checkReceipts, fail));
    max.addEventListener('click', () => ipc.win.toggleMaximize().then(sync).catch(fail));
    $('#win-close').addEventListener('click', () => ipc.win.close().then(checkReceipts, fail));
    trackUnsub(ipc.win.onResized(() => { checkReceipts(); sync().catch(() => {}); })).then(() => sync()).catch(() => {});
  }

  /* ---------- 뷰어의 [다시 연결] (connect_peer 는 런처 전용 → localStorage 로 넘겨받음) ---------- */
  async function takeReconnect(raw) {
    if (!S.loaded || !raw) return;
    let m = null;
    try { m = TD.parseJSON(raw || 'null'); } catch (e) { return; }
    try { localStorage.removeItem(RECONNECT_KEY); } catch (e) { /* 무시 */ }
    if (!m?.peerId || !Number.isFinite(m.at) || Math.abs(Date.now() - m.at) > 15000) return;
    ipc.win.focus().catch(() => {});
    let p = S.peers.find((x) => x.peerId === m.peerId);
    if (!p || outdated()) { // 방금 다시 켜진 Tailscale 때문에 막지 않게 먼저 확인
      await refresh(true);
      p = S.peers.find((x) => x.peerId === m.peerId);
      if (!p) { missingPeer(); return; }
    }
    const r = row(p.peerId);
    if (r.phase === 'live' && r.sessionId && r.sessionId !== m.sessionId) { openViewer(r.sessionId); return; }
    if (r.phase === 'live') { syncState.viewerRev += 1; r.phase = 'idle'; r.sessionId = null; r.openIds = []; renderList(); }
    // 수신 요청은 사용자가 답하기 전이면 거부하지 않고, 다른 창을 닫은 뒤 다시 보여 줌
    if (S.approvalOpen && !S.approvalReq.busy) S.approvalOpen.close('requeue');
    while (TD.dialogOpen()) {
      if (!TD.closeTopDialog()) { TD.toast(t('열려 있는 창의 작업이 끝난 뒤 다시 연결하세요'), 'warn'); return; }
    }
    // A rebooted host may be on Winlogon even before the launcher refreshes.
    // Signing in again does not help against these two. Only known codes are taken from the storage, never a text.
    const refusal = m.reauthenticate === true ? ['host.disabled', 'auth.noModes'].find((code) => code === m.reason) : undefined;
    begin(p, !!m.viewOnly, { pinRequired: m.pinRequired === true, reauthenticate: m.reauthenticate === true, refusal });
  }
  window.addEventListener('storage', (e) => { if (e.key === RECONNECT_KEY && e.newValue) takeReconnect(e.newValue); });

  /* ---------- 바인딩 ---------- */
  const q = $('#q');
  const syncFind = () => q.parentElement.classList.toggle('has-q', !!S.q);
  q.addEventListener('input', (e) => { S.q = e.target.value; syncFind(); renderList(); });
  q.addEventListener('keydown', (e) => { if (e.key === 'Escape' && e.target.value) { e.preventDefault(); e.stopPropagation(); e.target.value = ''; S.q = ''; syncFind(); renderList(); } });
  $('#refresh').addEventListener('click', () => (S.loaded && !S.app ? retry() : refresh(false)));
  $('#empty-refresh').addEventListener('click', () => {
    if (offerTagSettings(tagListMessage())) { TD.settings.open('devices'); return; }
    if (S.peers.length) {
      S.q = ''; q.value = ''; syncFind();
      const hasFilter = TD.launcherFilters && TD.launcherFilters.countActive(currentFilter()) > 0;
      if (hasFilter) saveFilter(TD.launcherFilters.DEFAULTS);
      else renderList();
      q.focus();
    } else retry();
  });
  $('#disarm-chip')?.addEventListener('click', async () => {
    const host = S.app && S.app.host;
    if (!host?.enabled) return;
    const base = Math.max(Math.floor(Date.now() / 1000), Number.isFinite(host.hostDisarmAtUnix) ? host.hostDisarmAtUnix : 0);
    try {
      // Taken over before the settings are locked again: the reply still shows them unlocked.
      await TD.settings.withProof(async () => {
        const rev = hostRevision;
        TD.settings.readFirst();
        const next = await ipc.setHostDisarmAt(base + 3600);
        if (rev !== hostRevision) { TD.settings.markHostSyncNeeded(); await syncSessions(); } // newer news came first
        else if (next && S.app) { hostRevision += 1; S.app.host = TD.settings.adoptHostAnswer(next, S.app.host, S.app.service); }
      });
      renderSelf(); TD.settings.render();
      TD.toast(t('자동 해제 시간을 1시간 연장했습니다'), 'ok', { key: 'disarm-extend' });
    } catch (e) { TD.settings.readIfOutOfStep(e); TD.toast(ipc.errText(e), 'err', { key: 'disarm-extend' }); }
  });
  if (TD.launcherFilters && typeof TD.launcherFilters.mount === 'function') {
    filterUi = TD.launcherFilters.mount({
      toolsHost: $('.td-tools'),
      stripHost: $('#filter-strip-host'),
      getFilter: currentFilter,
      onChange: saveFilter,
      t,
    });
  }
  $('#hidden-toggle').addEventListener('click', () => toggleHidden());
  $('#hidden-restore-all').addEventListener('click', () => showAllHidden());
  $('#settings-btn').addEventListener('click', () => TD.settings.open());
  $('#self').addEventListener('click', () => TD.settings.open('host'));
  $('#help-btn').addEventListener('click', () => TD.guide.openSheet());
  document.addEventListener('keydown', (e) => {
    const typing = document.activeElement && /^(INPUT|TEXTAREA)$/.test(document.activeElement.tagName);
    if ((e.ctrlKey || e.metaKey) && (e.key === 'k' || e.key === 'K')) { e.preventDefault(); if (!TD.dialogOpen()) TD.palette.open(paletteItems); }
    else if ((e.ctrlKey || e.metaKey) && e.key === ',') { e.preventDefault(); if (!TD.dialogOpen()) TD.settings.open(); }
    else if (e.key === 'F1') { e.preventDefault(); if (!TD.dialogOpen() || document.querySelector('.guide-sheet')) TD.guide.openSheet(); }
    else if (e.key === '/' && !TD.dialogOpen() && !typing) { e.preventDefault(); q.focus(); }
    else if (e.key === 'Escape' && !TD.dialogOpen() && !e.defaultPrevented) { if (cancelLatest()) e.preventDefault(); }
  });
  TD.settings.init({
    getApp: () => S.app,
    getHostRevision: () => hostRevision,
    onHostMutated: () => { hostRevision += 1; },
    onAccessMutated: () => {
      accessRevision += 1;
      checkTagAccess(S.app.tailnet);
      if (S.app.tailnet.peerTagPolicyUnavailable) markTagListUnknown();
    },
    getServiceRevision: () => syncState.svcRev,
    onServiceMutated: () => { syncState.svcRev += 1; receiptConsoleChanged(); },
    needsAuthentication, applyLocked, applyInbound, applyDefaultInbound, applyPeerTagPolicy, previewPeerTags, peerRules,
    applyViewOnly, inboundNote, peerName: nameById,
    listKnown: () => !looksOld(), readHost: syncSessions, lookedInVain: () => looks >= LOOKS,
    onChange: () => { renderSelf(); renderNotice(); renderList(); },
  });
  initWindowControls();
  TD.i18n.onChange(() => { renderAll(); filterUi?.sync(currentFilter()); labelMax(); if (rxBox) rxBox.setAttribute('aria-label', t('받는 파일')); });

  /* 이벤트 구독을 모두 마친 뒤 load() — 웹뷰 재로드 때 등록 공백 0 */
  const subs = [];
  const deaf = []; // 구독하지 못한 이벤트
  const on = (ev, fn) => subs.push(trackUnsub(ipc.listen(ev, fn), () => deaf.push(ev)));
  // 앱 상태를 아직 못 읽었으면 PC 목록이 와도 [다시 시도] 안내를 남겨 둠
  on(ipc.EVENTS.peersUpdated, (tn) => {
    // A list can identify an account change, but cannot establish that an
    // unavailable policy has recovered. Only a paired read can do that.
    if (!tn || tagListPending) return;
    ++refreshSeq;
    if (S.app) S.notice = null;
    if (S.app?.tailnet?.peerTagPolicyUnavailable) tn.peerTagPolicyUnavailable = true;
    applyTailnet(tn);
  });
  on(ipc.EVENTS.approvalRequested, queueApproval);
  on(ipc.EVENTS.connectStage, onStage);
  on(ipc.EVENTS.deviceRemembered, (result) => {
    const r = S.rows.get(result?.peerId);
    if (!result?.sessionId || r?.sessionId !== result.sessionId || r.pendingRemember !== result.sessionId
      || (r.phase !== 'connecting' && r.phase !== 'live')) return;
    r.pendingRemember = null;
    rememberResult(result.peerId, result.expiresAtUnix);
  });
  on(ipc.EVENTS.hostStateChanged, (hc) => {
    if (!hc) return;
    if (!S.app) { missedHostEvent = true; return; }
    const was = S.app.host && S.app.host.enabled;
    hostRevision += 1;
    // The app gives up what it read from the service only when Windows says that the service has stopped. The status on show is older.
    if (S.app.service && S.app.host?.state?.[0] === 's' && hc.state?.[0] === 'a') S.app.service = Object.assign({}, S.app.service, { runningAsSystem: false, serviceRuns: false });
    S.app.host = hc;
    showRecovery(hc);
    refreshDeviceAccess();
    syncState.svcEventEpoch += 1;
    syncServiceStatus(true);
    renderSelf(); renderHostLive(); renderList(); TD.settings.render();
    // 설정에서 직접 끄는 중이면 그 결과 알림으로 충분함
    if (was && !hc.enabled && !TD.settings.hostDoubt(S.app) && !TD.settings.turningHostOff()) TD.toast(t('원격 허용이 꺼졌습니다 · 설정 › 원격 수신 보안에서 다시 켜세요'), 'warn', { key: 'host-stop', action: { label: t('설정'), run: () => TD.settings.open('host') } });
  });
  on(ipc.EVENTS.uiPreferencesChanged, (p) => { if (p) { if (!S.app) missedHostEvent = true; applyPrefs(p, true); TD.settings.render(); renderHostLive(); renderList(); } });
  on(ipc.EVENTS.sessionState, (info) => {
    if (!info) return;
    // 나를 제어 중인 PC(수신 세션) — 발신 행과 무관. isHost 가 없는 구버전 백엔드는 알려진 세션 ID 로만 구분
    if (info.isHost === true || (info.isHost == null && isHostSession(info))) { adoptHostSession(info, !HL.busy.has('disconnect') && !HL.busy.has('policy')); return; }
    syncState.viewerRev += 1;
    const r = row(info.peerId);
    if (info.state !== 'connected' && r.pendingRemember === info.sessionId) r.pendingRemember = null;
    if (info.state === 'connected' || info.state === 'reconnecting') {
      if (r.phase !== 'connecting' && r.phase !== 'live' && r.cancelledAt) return;
      if (r.phase !== 'connecting' && r.sessionId !== info.sessionId) { syncSessions(); return; }
      if (r.phase === 'connecting') { r.sessionId = info.sessionId; return; } // 연결 흐름이 '화면 여는 중' 뒤 live 로 전환
      markLive(info);
    } else if (r.phase === 'connecting') { r.endedId = info.sessionId; // 연결 흐름이 창을 연 뒤 확인
    } else if (r.sessionId === info.sessionId && r.phase === 'live') { r.phase = 'idle'; r.sessionId = null; r.openIds = []; TD.toast(t('{name} 연결 종료', { name: nameById(info.peerId, info.peerName) })); }
    renderList();
  });
  on(ipc.EVENTS.serviceAlert, (a) => {
    if (!a?.message) return;
    // Every window gets it. The viewer of that connection shows it, if one is open.
    if (a.sessionId && liveRows().some((r) => r.sessionId === a.sessionId && r.openIds?.length)) return;
    TD.toast(ipc.alertText(a), a.level === 'error' ? 'err' : 'warn');
  });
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
  const resume = () => {
    receiptFailures = 0;
    uncertainReads = 0;
    checkReceipts();
    resyncApprovals();
    // 창을 닫아 둔 사이 Tailscale 이 돌아왔을 수 있음 → 다음 15초를 기다리지 않음
    if (S.loaded && (looksOld() || S.app?.tailnet?.peerTagPolicyUnavailable) && !rowMenu) refresh(true);
  };
  window.addEventListener('focus', resume);
  window.addEventListener('blur', checkReceipts);
  document.addEventListener('visibilitychange', () => { if (document.hidden) checkReceipts(); else resume(); });
  const refreshTimer = setInterval(() => { if (!document.hidden && (S.app || !S.notice) && S.loaded && !rowMenu) refresh(true); }, 15000); // 응답이 없던 Tailscale 이 돌아오면 스스로 풀림
  window.addEventListener('pagehide', () => {
    unloaded = true;
    clearReceipts();
    clearInterval(refreshTimer);
    if (busyTimer) { clearInterval(busyTimer); busyTimer = 0; }
    if (disarmTimer) { clearInterval(disarmTimer); disarmTimer = 0; }
    for (const off of unsubs.splice(0)) { try { off(); } catch { /* ignore */ } }
    filterUi?.destroy();
  });
  ipc.detectH264();
  Promise.all(subs).then(load).finally(() => {
    if (!deaf.length) return;
    console.warn('listen', deaf.join(' '));
    // 표시 언어를 읽은 뒤에 알림. 트레이에 있다가 나중에 창을 열어도 보이게 오래 둠
    TD.toast(t('새 연결 요청이나 상태 변화가 바로 표시되지 않을 수 있습니다 · 앱을 다시 시작하세요'), 'err', { key: 'listen', ms: 600000 });
  });
  /* QA 진단용 읽기 전용 상태 */
  TD.launcherState = () => ({ rows: Array.from(S.rows.entries()).map(([id, r]) => ({ id, phase: r.phase, stage: r.stage, sessionId: r.sessionId || null, error: r.error || null })), approvals: S.approvals.map((a) => a.requestId), approvalOpen: S.approvalReq ? S.approvalReq.requestId : null, answered: Array.from(S.answered), rxActive: RX.size, rxDismissed: RX_DISMISSED.size, hostSession: hostSession() ? Object.assign({}, hostSession()) : null, hidden: { ids: hiddenIds().slice(), open: S.hiddenOpen }, filter: currentFilter() });
})();

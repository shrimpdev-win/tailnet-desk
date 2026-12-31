/* 브라우저 미리보기 / headless QA 전용 시뮬레이션 어댑터 (Tauri 환경에서는 호출되지 않음).
 * - 20개 커맨드와 6개 이벤트를 계약 DTO(camelCase) 모양 그대로 흉내 냅니다.
 * - poll_viewer_frame 은 §8.2 34바이트 빅엔디안 헤더 + DirtyRect(24B) + payload 바이너리를 실제로 만듭니다
 *   (키프레임 = codec 1 Raw BGRA, 이후 변경분 = codec 2 사각형별 독립 zlib 스트림).
 * - 세션은 localStorage 로 런처 창 ↔ 뷰어 창 간에 공유합니다.
 * - v1.2: 모니터별 창 레지스트리(localStorage) · 파일 전송 진행 · TOFU 지문 불일치를 흉내 냅니다.
 * - v0.3(§10): 창 단위 모니터 집합(viewer-<sid>-w<n>, 스플릿) · 모니터별 화면 · 재연결 유예 · 양방향 클립보드 ·
 *   전송 이력(폴더 열기/경로 복사) · UiPreferences 확장 + ui-preferences-changed · authModes · [td:<code>] 오류.
 * - v0.4(§11): 연결 단계 이벤트(connect-stage) · cancel_connect · 승인 스냅숏 · host-state-changed · 0모니터 대기(waitingDisplay) ·
 *   UAC 보류(desktopHeld) · uipiBlocked · VDD 설치/추가/제거 · 수신 폴더 선택 · 파일 선택 보내기 · 전송 목록 · 별칭 · 자석 모드.
 * URL 옵션: ?mock=1&scenario=empty|error|stress&approval=1&tofu=1&qadelay=ms&qaconnect=ms&fwfail=unauth|legacy|offline&qabusy=ms
 *          &nostage=1 (단계 이벤트 없는 구버전) &fpfail=1 (지문 탐색 실패 · 불일치 아님) &nomon=1 (MEDIA-HTPC 모니터 0개)
 *          &remotevdd=1 (원격 가상 화면 허용) &vdd=none|ready|restart|enum &pickdir=cancel &dirfail=1 &pickcancel=1
 * - v1.1.0: 원격 해상도(목록 · 적용 · 15초 확정 · 되돌리기 · 원본 복원) · 호스트 화면 가리기 · 클라이언트 화면 가리기(호스트 일시 중지) ·
 *   수신 세션(isHost) 끊기/가리기. &confirmMs=ms (확정 대기 단축 · QA) &displayMode=0 (해상도 미지원 호스트) &modefail=1
 *   &hostCurtain=1|0 (원격 호스트의 가리기 허용 — 생략하면 이 PC 의 설정을 따라감) &curtain=legacy|unsupported &privacyfail=1
 *   &selfip=100.x.y.z (내 Tailscale IP · 긴 주소 배치 확인용)
 * - v1.1.0 polish: 해상도 목록은 크기당 1개(현재 크기는 현재 모드, 그 외는 60Hz) · &rawmodes=1 (주사율별로 중복된 구버전 호스트 목록) ·
 *   TD.mock.confirmFail = '<code>' (유지/되돌리기를 일시 거절 · 미확정 변경은 그대로) · 런처 PC 숨기기(hiddenPeerIds · set_peer_hidden · set_hidden_peers).
 *   TD.mock.revertCode = '<code>' (공유를 일시 중지할 때 미확정 해상도를 되돌린 이유로 보낼 코드).
 * - PC별 접근 제어: lockedPeerIds(set_peer_locked) · deviceAccess.host.peerRules(set_peer_inbound_policy).
 *   &locked=<peerId,…> · &rules=<peerId:trusted|blocked|alwaysApprove,…> · &inbound=allowAll|alwaysApprove|allowlistOnly (저장값이 없을 때의 초기 상태)
 *   &rulefail=1 (수신 정책 저장 실패) · 실제로 적용되는 정책은 effectiveInbound(기본 정책 × PC별 정책) 한 곳에서 계산합니다.
 * - &intro=1 (처음 연결할 때의 툴바 안내 · 생략하면 이미 본 것으로 둠)
 *   simulateHost(id, { auth: 'approval' | 'pin' | 'remembered' }) — 항상 승인으로 바꾸면 승인 창으로 들어온 세션만 유지됩니다. */
(function () {
  'use strict';
  if (typeof window.__TAURI_INTERNALS__?.invoke === 'function') return;
  const TD = window.TD;
  const P = TD.params();
  const scenario = P.get('scenario') || 'default';
  const QA_DELAY = Math.min(600000, Math.max(0, Number(P.get('qadelay')) || 0));
  const QA_CONNECT = Math.min(600000, Math.max(0, Number(P.get('qaconnect')) || 0));
  if (P.get('intro') !== '1') localStorage.setItem('td.toolbarIntro', '3');
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
  const SKEY = 'td.mock.sessions';
  const WINDOW_GRACE_MS = 3000; // for a viewer page that reloads
  const PKEY = 'td.mock.prefs';
  const UKEY = 'td.mock.uac';
  const CONFIRM_MS = P.has('confirmMs') ? Math.min(600000, Math.max(100, Number(P.get('confirmMs')) || 0)) : 15000;
  const CONFIRM_SECS = Math.max(1, Math.ceil(CONFIRM_MS / 1000));
  const WKEY = 'td.mock.wins';
  const ACTION_KEY = 'td.mock.actions.';
  const ACTION_STORE = 'td.mock.clientActions';
  const snapshots = new Map();
  // Like the backend: the disconnect key is only written when it is set.
  const clientKeys = ({ viewerShortcuts: { disconnect, ...viewer }, moveWindow }) =>
    ({ viewer: disconnect ? { ...viewer, disconnect } : viewer, moveKey: moveWindow.localShortcut });
  function peerActions({ mode, side, columns, actions, moveWindow }) {
    const result = { mode, side, columns, actions };
    if (moveWindow.position || moveWindow.iconPng || moveWindow.label !== '창 옮기기' || moveWindow.icon !== 'window')
      result.moveWindow = { ...moveWindow, localShortcut: null };
    return result;
  }
  function actionStore() {
    const saved = localStorage.getItem(ACTION_STORE);
    if (saved) return TD.parseJSON(saved);
    // Match native migration. Reading old per-peer records is side-effect free.
    const defaults = clientKeys(TD.quick.defaults());
    const book = { version: 5, shortcuts: defaults, peers: Object.create(null) };
    for (const key of Object.keys(localStorage).filter(k => k.startsWith(ACTION_KEY)).sort()) {
      const cfg = TD.quick.fromStored(TD.parseJSON(localStorage.getItem(key)));
      book.peers[key.slice(ACTION_KEY.length)] = peerActions(cfg);
      const keys = clientKeys(cfg);
      if (book.shortcuts === defaults && JSON.stringify(keys) !== JSON.stringify(defaults)) book.shortcuts = keys;
    }
    return book;
  }
  function readActions(peerId) {
    const book = actionStore();
    const cfg = TD.quick.defaults();
    if (Object.hasOwn(book.peers, peerId)) Object.assign(cfg, book.peers[peerId]);
    cfg.viewerShortcuts = book.shortcuts.viewer;
    cfg.moveWindow.localShortcut = book.shortcuts.moveKey;
    return JSON.stringify(TD.quick.normalize(cfg));
  }
  function checkedActions(peerId) {
    const json = readActions(peerId);
    if (snapshots.get(peerId) !== json) throw '빠른 액션 설정이 변경되었거나 만료되었습니다. 창을 새로고침한 후 다시 시도하세요.';
    return TD.parseJSON(json);
  }
  const TKEY = 'td.mock.trust';
  // Synthetic metadata only. The real credentials live in the native store.
  const DEVICE_KEY = 'td.mock.devices';
  const offers = new Map();
  const nowSeconds = () => Math.floor(Date.now() / 1000);
  const supportsRemember = P.get('rememberLegacy') !== '1';
  const legacyTags = P.get('tagLegacy') === '1';
  const allowRemoteRemember = supportsRemember && P.get('remember') === '1';
  function deviceData() {
    const raw = localStorage.getItem(DEVICE_KEY);
    let data;
    if (raw !== null) {
      try { data = TD.parseJSON(raw); }
      catch (e) { if (!(e instanceof SyntaxError)) throw e; }
    }
    if (!Array.isArray(data?.host?.devices) || !Array.isArray(data.remembered)) {
      data = { host: { enabled: P.get('rememberPolicy') === '1', devices: [] }, remembered: [] };
      if (raw !== null) data.host.peerTagPolicy = null; // unreadable store, not a new installation
    }
    data.host.devices = data.host.devices.filter(item => item.expiresAtUnix > nowSeconds());
    if (!Array.isArray(data.host.peerRules)) data.host.peerRules = initialRules();
    // Migrate old records only. A current provider omitting its policy, or a
    // stored null in place of a list, is not evidence that filtering is off.
    if (data.host.peerTagPolicy === undefined && data.host.peerTagPolicySupported !== true) {
      data.host.peerTagPolicy = { network: '', dnsSuffix: '', tags: [] };
    }
    const policy = data.host.peerTagPolicy;
    if (policy && typeof policy === 'object') {
      if (policy.blockedTags === undefined) policy.blockedTags = [];
      if (policy.disabled === undefined) policy.disabled = false;
      if (Array.isArray(policy.inactiveTags) && !policy.inactiveTags.length) delete policy.inactiveTags;
    }
    if (data.host.peerTagPolicySupported === undefined) data.host.peerTagPolicySupported = true;
    if (!DEFAULT_INBOUND.includes(data.host.defaultInboundPolicy)) data.host.defaultInboundPolicy = DEFAULT_INBOUND.includes(P.get('inbound')) ? P.get('inbound') : 'allowAll';
    data.remembered = data.remembered.filter(item => item.expiresAtUnix > nowSeconds());
    return data;
  }
  const INBOUND = ['default', 'trusted', 'alwaysApprove', 'blocked'];
  const DEFAULT_INBOUND = ['allowAll', 'alwaysApprove', 'allowlistOnly'];
  function initialRules() {
    const raw = P.get('rules');
    if (raw === 'none') return [];
    if (raw === 'sample') {
      const now = nowSeconds();
      return [
        { peerId: 'nT7kQ2CNTRL', peerName: 'OFFICE-DESKTOP', peerIp: '100.101.24.17', policy: 'trusted', viewOnlyOnly: false, updatedAtUnix: now - 3600 },
        { peerId: 'hT0v8CCNTRL', peerName: 'MEDIA-HTPC', peerIp: '100.72.9.201', policy: 'trusted', viewOnlyOnly: true, updatedAtUnix: now - 1800 },
        { peerId: 'rP5m2DCNTRL', peerName: 'PARENTS-PC', peerIp: '100.115.60.33', policy: 'alwaysApprove', viewOnlyOnly: false, updatedAtUnix: now - 900 },
        { peerId: 'oN1w4ECNTRL', peerName: 'OLD-WIN10-NAS', peerIp: '100.67.3.90', policy: 'blocked', viewOnlyOnly: false, updatedAtUnix: now - 600 },
      ];
    }
    const viewOnlyIds = new Set((P.get('viewOnly') || '').split(',').filter(Boolean));
    const list = (raw || '').split(',').map(rule => rule.split(':')).filter(rule => INBOUND.indexOf(rule[1]) > 0).map(([peerId, policy]) => {
      const p = state.tailnet.peers.find(x => x.peerId === peerId);
      return { peerId, peerName: p ? p.hostName : peerId, peerIp: p ? p.tailscaleIp : '', policy, viewOnlyOnly: viewOnlyIds.has(peerId), updatedAtUnix: nowSeconds() };
    });
    for (const peerId of viewOnlyIds) {
      if (!list.some(r => r.peerId === peerId)) {
        const p = state.tailnet.peers.find(x => x.peerId === peerId);
        list.push({ peerId, peerName: p ? p.hostName : peerId, peerIp: p ? p.tailscaleIp : '', policy: 'default', viewOnlyOnly: true, updatedAtUnix: nowSeconds() });
      }
    }
    return list;
  }
  // ipc.js loads after this adapter. Look up the shared wire contract only when invoked.
  function tagPolicyLoosens(next, prior) {
    if (!TD.peerTags.restricted(prior)) return false;
    if (!TD.peerTags.restricted(next) || next.network !== prior.network || next.dnsSuffix !== prior.dnsSuffix) return true;
    const before = TD.peerTags.effective(prior), after = TD.peerTags.effective(next);
    return (before.tags.length && (!after.tags.length || after.tags.some(tag => !before.tags.includes(tag))))
      || before.blockedTags.some(tag => !after.blockedTags.includes(tag));
  }
  function tagPolicy(host) {
    const policy = host.peerTagPolicy;
    if (state.tailnet.peerTagPolicyUnavailable || !TD.peerTags.valid(policy) || typeof host.peerTagPolicySupported !== 'boolean'
      || (policy.network && (!supportsRemember || legacyTags || !host.peerTagPolicySupported))) return null;
    return policy;
  }
  const freshTags = tn => !!(tn.running && !tn.stale && tn.tailnetName && tn.tagDnsSuffix);
  const sameTailnet = (tn, policy) => freshTags(tn) && tn.tailnetName === policy.network && tn.tagDnsSuffix.toLowerCase() === policy.dnsSuffix;
  const verifiedTags = (tn, p) => !!p && p.peerId !== tn.selfPeerId && !p.keyExpired
    && Array.isArray(p.tags) && p.tags.every(TD.peerTags.validTag);
  function allowsTags(policy, p) {
    if (!policy) return false;
    if (!TD.peerTags.restricted(policy)) return true;
    return sameTailnet(state.tailnet, policy) && verifiedTags(state.tailnet, p)
      && TD.peerTags.matches(TD.peerTags.effective(policy), p.tags);
  }
  // Filter only the outgoing snapshot. A later clear must see the full, current source list.
  function shownTailnet(host) {
    const tn = state.tailnet, policy = tagPolicy(host);
    if (!policy) return { ...tn, peers: [], peerTagPolicyUnavailable: true };
    const limited = TD.peerTags.restricted(policy);
    if (legacyTags || !freshTags(tn)) return limited ? { ...tn, peers: [] } : tn;
    const active = limited && sameTailnet(tn, policy) ? TD.peerTags.effective(policy) : null;
    const peers = limited ? [] : tn.peers;
    const groups = new Map();
    let untaggedPeerCount = 0;
    for (const p of tn.peers) {
      if (!verifiedTags(tn, p)) continue;
      if (active && TD.peerTags.matches(active, p.tags)) peers.push(p);
      if (!p.tags.length) { untaggedPeerCount++; continue; }
      const key = p.tags.join(',');
      const group = groups.get(key);
      if (group) group.count++;
      else groups.set(key, { tags: p.tags, count: 1 });
    }
    return { ...tn, peers, tagGroups: [...groups.values()], untaggedPeerCount };
  }
  function requirePeerTags(peer) {
    const policy = tagPolicy(deviceData().host);
    if (!policy) throw 'Peer tag policy unavailable';
    if (!allowsTags(policy, peer)) throw 'Peer tag not allowed';
  }
  const currentRule = (rule, peerId) => rule.peerId === peerId && (!rule.network || rule.network === state.tailnet.tailnetName);
  // Same matrix as effective_inbound_policy in crates/protocol: 'normal' | 'alwaysApprove' | 'blocked'.
  function inboundRule(host, peerId) {
    const peer = host.peerRules.find(rule => currentRule(rule, peerId))?.policy || 'default';
    if (peer === 'blocked') return 'blocked';
    if (peer === 'trusted') return 'normal';
    if (host.defaultInboundPolicy === 'allowlistOnly') return 'blocked';
    return host.defaultInboundPolicy === 'alwaysApprove' || peer === 'alwaysApprove' ? 'alwaysApprove' : 'normal';
  }
  function effectiveInbound(host, peerId, scope = tagPolicy(host)) {
    if (!scope || (TD.peerTags.restricted(scope) && !allowsTags(scope, state.tailnet.peers.find(p => p.peerId === peerId)))) return 'blocked';
    return inboundRule(host, peerId);
  }
  /* What the app sends as DeviceAccess (crates/protocol): an empty peerRules and a viewOnlyOnly that is false are left out. */
  function accessDto({ peerRules, ...rest }) {
    if (legacyTags) { delete rest.peerTagPolicySupported; delete rest.peerTagPolicy; }
    if (peerRules.length) rest.peerRules = peerRules.map(({ viewOnlyOnly, ...rule }) => (viewOnlyOnly ? { ...rule, viewOnlyOnly } : rule));
    return rest;
  }
  function reviewIncoming(host, tags = tagPolicy(host)) {
    const policy = peerId => effectiveInbound(host, peerId, tags);
    state.approvals = state.approvals.filter(r => policy(r.peerId) !== 'blocked');
    const now = hostSess && policy(hostSess.peerId);
    if (hostSess && (now === 'blocked' || now === 'alwaysApprove' && hostAuth !== 'approval')) {
      const gone = Object.assign({}, hostSess, { state: 'disconnected', privacyPaused: false, hostCurtainActive: false });
      hostSess = null;
      emit('tailnet://session-state', gone);
    }
  }
  function enforceInbound(data) {
    // A rule change can revoke a grant. A tag restriction only checks it at use time.
    data.host.devices = data.host.devices.filter(item => {
      const p = state.tailnet.peers.find(x => x.tailscaleIp === item.peerIp);
      return inboundRule(data.host, p ? p.peerId : item.peerId) === 'normal';
    });
    saveDevices(data);
    reviewIncoming(data.host);
    toldHost();
    return accessDto(data.host);
  }
  async function enforceTags(host) {
    const policy = tagPolicy(host);
    if (policy && !TD.peerTags.restricted(policy)) return;
    reviewIncoming(host, policy);
    const permitted = id => allowsTags(policy, state.tailnet.peers.find(p => p.peerId === id));
    for (const [id, pending] of connecting) if (!permitted(id)) pending.cancelled = true;
    for (const session of Object.values(readSessions())) {
      if (isLive(session) && !permitted(session.peerId)) await handlers.disconnect_session(session);
    }
  }
  function saveDevices(data) {
    localStorage.setItem(DEVICE_KEY, JSON.stringify(data));
  }
  function saveRemembered(info, expiresAtUnix) {
    const { sessionId, peerId, peerName, viewOnly } = info;
    const data = deviceData();
    data.remembered = data.remembered.filter(item => item.peerId !== peerId);
    data.remembered.push({ id: 'saved-' + peerId, peerId, peerName, viewOnly, expiresAtUnix });
    saveDevices(data);
    if (viewOnly) updateSession(sessionId, { rememberViewOnly: true });
    return expiresAtUnix;
  }
  function onRememberSession(info) {
    const { sessionId, peerId } = info;
    const offer = offers.get(sessionId);
    if (!offer) return;
    if (info.state !== 'connected') { offers.delete(sessionId); return; }
    if (!offer.armed || info.activeDesktop !== 'default' || info.displayState === 'desktopHeld' || info.uipiBlocked || info.privacyPaused) return;
    offers.delete(sessionId);
    const now = nowSeconds();
    const allowed = allowRemoteRemember && P.get('rememberError') !== '1' && now >= offer.authenticatedAt && now <= offer.authenticatedAt + 15 * 60
      && offer.viewOnly === info.viewOnly && effectiveInbound(deviceData().host, peerId) === 'normal';
    const expiresAtUnix = allowed ? saveRemembered(info, now + 86400) : null;
    emit('tailnet://device-remembered', { sessionId, peerId, expiresAtUnix });
  }
  function resetIncomingDevices() {
    const data = deviceData();
    data.host.devices = [];
    saveDevices(data);
    emit('tailnet://host-state-changed', JSON.parse(JSON.stringify(hostDto())));
  }
  const MAX_VIEWER_SESSIONS = 4;

  /* ---------- 데이터 ---------- */
  const MON = {
    m1: { id: 1, name: '모니터 1', width: 1920, height: 1080, originX: 0, originY: 0, dpiScalePercent: 100, isPrimary: true, isVirtual: false },
    m2: { id: 2, name: '모니터 2', width: 2560, height: 1440, originX: 1920, originY: -180, dpiScalePercent: 150, isPrimary: false, isVirtual: false },
    vdd: { id: 3, name: '가상 모니터 (VDD)', width: 1920, height: 1080, originX: 4480, originY: 0, dpiScalePercent: 100, isPrimary: false, isVirtual: true },
    vddOnly: { id: 1, name: '가상 모니터 (VDD)', width: 1920, height: 1080, originX: 0, originY: 0, dpiScalePercent: 100, isPrimary: true, isVirtual: true },
    lap: { id: 1, name: '내장 디스플레이', width: 1920, height: 1200, originX: 0, originY: 0, dpiScalePercent: 125, isPrimary: true, isVirtual: false },
  };
  const PEER_MONS = { nT7kQ2CNTRL: ['m1', 'm2', 'vdd'], pL3x9ACNTRL: ['lap'], hT0v8CCNTRL: P.get('nomon') === '1' ? [] : ['vddOnly'], rP5m2DCNTRL: ['m1'], oN1w4ECNTRL: ['m1'] };
  const peer = (peerId, hostName, ip, os, online, kind, ms, unattended, locked, extra) => Object.assign({
    peerId, hostName, dnsName: hostName.toLowerCase() + '.shrimp-home.ts.net', tailscaleIp: ip, os, online,
    connectionKind: online ? kind : 'offline', latencyMs: online ? ms : null, unattendedReady: unattended, screenLocked: locked,
    keyExpiryUnix: null, keyExpiresInSecs: null, keyExpired: false, tags: [],
  }, extra || {});
  function basePeers() {
    const now = nowSeconds();
    return [
      peer('nT7kQ2CNTRL', 'OFFICE-DESKTOP', '100.101.24.17', 'Windows 11 Pro 24H2', true, 'direct', 12, true, false, { tags: ['tag:dev', 'tag:office'] }),
      peer('pL3x9ACNTRL', 'STUDY-LAPTOP', '100.88.142.5', 'Windows 11 Home 23H2', true, 'derp', 68, false, true, { tags: ['tag:dev'] }),
      peer('hT0v8CCNTRL', 'MEDIA-HTPC', '100.72.9.201', 'Windows 10 Home 22H2', true, 'direct', 4, true, false, {
        keyExpiryUnix: now + 5 * 86400, keyExpiresInSecs: 5 * 86400, keyExpired: false,
      }),
      peer('rP5m2DCNTRL', 'PARENTS-PC', '100.115.60.33', 'Windows 11 Home 24H2', true, 'derp', 96, false, false, { tags: ['tag:office-west'] }),
      peer('oN1w4ECNTRL', 'OLD-WIN10-NAS', '100.67.3.90', 'Windows 10 Pro 22H2', false, 'offline', null, true, false, {
        keyExpiryUnix: now - 86400, keyExpiresInSecs: null, keyExpired: true,
      }),
    ];
  }
  function stressPeers() {
    const out = basePeers();
    const names = ['DESIGN-WORKSTATION-RTX4090-3F-EAST-WING-LONG-HOSTNAME', '회계팀-공용-PC-02-본관-3층-창가-자리-매우-긴-이름', 'LAB-NODE', 'KIOSK-LOBBY', 'RENDER-FARM', 'DEV-BOX', 'CLASSROOM-PC', 'BUILD-AGENT'];
    let seed = 11;
    const rnd = () => { seed = (seed * 16807) % 2147483647; return seed / 2147483647; };
    for (let i = 0; i < 41; i++) {
      const online = rnd() > 0.18, derp = rnd() > 0.55;
      const ms = !online ? null : i === 3 ? 999 : Math.round(derp ? 40 + rnd() * 260 : 1 + rnd() * 30);
      out.push(peer('sX' + (1000 + i), i < 2 ? names[i] : names[i % names.length] + '-' + String(i + 1).padStart(2, '0'),
        '100.' + (64 + Math.floor(rnd() * 63)) + '.' + Math.floor(rnd() * 255) + '.' + (1 + Math.floor(rnd() * 253)),
        rnd() > 0.5 ? 'Windows 11 Pro 24H2' : 'Windows 10 Home 22H2', online, derp ? 'derp' : 'direct', ms, rnd() > 0.5, online && rnd() > 0.7));
    }
    return out;
  }

  const TOOLBAR_IDS = TD.TOOLBAR_ITEMS;
  const PRESETS = ['primary', 'split', 'allWindows', 'last'];
  const QUALITY_FPS = new Map([['auto', 60], ['sharpText', 30], ['balanced', 60], ['lowBandwidth', 24]]);
  const DEFAULT_PREFS = {
    theme: 'system', closeToTray: true, defaultQuality: 'auto', showRemoteBanner: false, language: 'system', hiddenToolbarItems: TD.DEFAULT_HIDDEN, toolbarDefaultsV2: true, clipboardAutoSync: false, shareClipboardToViewer: false, autoCopySentFilePath: false, peerConnectPresets: {},
    monitorBarCollapsed: false,
    minimizePowerSave: true,
    // v0.4 (§11.4)
    toolbarClickOnly: false, fileReceiveDir: null, peerAliases: {}, magneticSnap: true, autoCreateVddOnHeadless: false, allowRemoteVddControl: false, cleanupTempVddOnDisconnect: false, autoStartWithWindows: false, allowUacControl: false,
    // v1.1.0: 호스트 화면 가리기는 opt-in
    allowHostCurtain: false,
    // v1.2 Plan A: 호스트 HEVC 광고 런타임 스위치 (기본 OFF)
    allowHevc: false,
    // v1.1.0 polish: 런처 목록에서 숨긴 PC
    hiddenPeerIds: [],
    // 발신 연결을 잠근 PC
    lockedPeerIds: (P.get('locked') || '').split(',').filter(Boolean),
    // v1.3: 4K 돋보기 · 런처 지속 중첩 필터 · 키 만료 D-14 알림 닫기 이력
    loupeShape: 'square',
    loupeSize: 'md',
    loupeZoom: 2.0,
    launcherFilter: { tier: 'all', onlineOnly: false, excludeLocked: false, viewOnlyOnly: false },
    dismissedKeyExpiries: {},
  };
  /* state.rs 와 같은 정규화: 트림 · 빈 값/128바이트 초과/제어 문자 제외 · 순서를 지킨 중복 제거 · 최대 256개 */
  const MAX_HIDDEN_PEERS = 256;
  function normHidden(list) {
    const out = [];
    for (const raw of Array.isArray(list) ? list : []) {
      if (out.length >= MAX_HIDDEN_PEERS) break;
      if (typeof raw !== 'string') continue;
      const id = raw.trim();
      if (!id || new TextEncoder().encode(id).length > 128 || /[\u0000-\u001f\u007f-\u009f]/.test(id) || out.includes(id)) continue;
      out.push(id);
    }
    return out;
  }
  /* §11.4 별칭: 트림 1..=48자 · 제어문자 금지 */
  const aliasOk = (v) => typeof v === 'string' && v.trim().length >= 1 && v.trim().length <= 48 && !/[\u0000-\u001f\u007f]/.test(v);
  /* state.rs 와 같은 규칙: 모든 신규 필드는 기본값 보정 · 허용값 검증 (구버전 저장값도 읽힘) */
  function normPrefs(p) {
    const o = Object.assign({}, DEFAULT_PREFS, p || {});
    const presets = {};
    Object.entries(o.peerConnectPresets && typeof o.peerConnectPresets === 'object' ? o.peerConnectPresets : {}).slice(0, 64).forEach(([k, v]) => { if (PRESETS.includes(v)) presets[k] = v; });
    return {
      theme: ['system', 'light', 'dark'].includes(o.theme) ? o.theme : 'system',
      closeToTray: !!o.closeToTray,
      defaultQuality: QUALITY_FPS.has(o.defaultQuality) ? o.defaultQuality : 'auto',
      showRemoteBanner: !!o.showRemoteBanner,
      language: ['system', 'ko', 'en', 'zh', 'ja'].includes(o.language) ? o.language : 'system',
      toolbarDefaultsV2: true,
      hiddenToolbarItems: Array.from(new Set(TD.toolbarHidden(p).filter((x) => TOOLBAR_IDS.includes(x)))),
      clipboardAutoSync: o.clipboardAutoSync === true,
      shareClipboardToViewer: o.shareClipboardToViewer === true,
      autoCopySentFilePath: o.autoCopySentFilePath === true,
      peerConnectPresets: presets,
      toolbarClickOnly: o.toolbarClickOnly === true,
      monitorBarCollapsed: o.monitorBarCollapsed === true,
      minimizePowerSave: o.minimizePowerSave !== false,
      fileReceiveDir: typeof o.fileReceiveDir === 'string' && o.fileReceiveDir ? o.fileReceiveDir : null,
      peerAliases: Object.fromEntries(Object.entries(o.peerAliases && typeof o.peerAliases === 'object' ? o.peerAliases : {}).filter(([, v]) => aliasOk(v)).slice(0, 64).map(([k, v]) => [k, v.trim()])),
      magneticSnap: o.magneticSnap !== false,
      autoCreateVddOnHeadless: !!o.autoCreateVddOnHeadless,
      autoStartWithWindows: !!o.autoStartWithWindows,
      allowRemoteVddControl: !!o.allowRemoteVddControl,
      cleanupTempVddOnDisconnect: !!o.cleanupTempVddOnDisconnect,
      allowUacControl: o.allowUacControl === true,
      allowHostCurtain: o.allowHostCurtain === true,
      allowHevc: o.allowHevc === true,
      hiddenPeerIds: normHidden(o.hiddenPeerIds),
      lockedPeerIds: normHidden(o.lockedPeerIds),
      loupeShape: ['square', 'rounded', 'circle'].includes(o.loupeShape) ? o.loupeShape : 'square',
      loupeSize: ['sm', 'md', 'lg'].includes(o.loupeSize) ? o.loupeSize : 'md',
      loupeZoom: [1.5, 2.0, 3.0, 4.0].includes(Number(o.loupeZoom)) ? Number(o.loupeZoom) : 2.0,
      launcherFilter: {
        tier: ['all', 'trusted', 'normal', 'unblocked'].includes(o.launcherFilter?.tier) ? o.launcherFilter.tier : 'all',
        onlineOnly: !!o.launcherFilter?.onlineOnly,
        excludeLocked: !!o.launcherFilter?.excludeLocked,
        viewOnlyOnly: !!o.launcherFilter?.viewOnlyOnly,
      },
      dismissedKeyExpiries: Object.fromEntries(
        Object.entries(o.dismissedKeyExpiries && typeof o.dismissedKeyExpiries === 'object' ? o.dismissedKeyExpiries : {})
          .filter(([k, v]) => typeof k === 'string' && k.trim() && Number.isFinite(Number(v)) && Number(v) > 0)
          .slice(0, 64)
          .map(([k, v]) => [k.trim(), Math.floor(Number(v))])
      ),
    };
  }
  function storedPrefs() {
    try { return TD.parseJSON(localStorage.getItem(PKEY) || 'null'); } catch { return null; }
  }
  function loadPrefs() {
    try { return normPrefs(storedPrefs()); } catch { return normPrefs(null); }
  }
  /* §11.3 VirtualDisplayStatus 확장 — ?vdd=none|ready|restart|enum */
  function vddStatus() {
    const k = P.get('vdd') || (scenario === 'stress' ? 'ready' : 'none');
    const driverState = { none: 'notInstalled', ready: 'ready', restart: 'restartRequired', enum: 'enumerationError' }[k] || 'notInstalled';
    const managed = driverState === 'ready' && scenario === 'stress' ? [3] : [];
    return {
      detected: driverState !== 'notInstalled', driverName: driverState !== 'notInstalled' ? 'MttVDD (Virtual Display Driver)' : null,
      displayCount: 2 + managed.length, headlessDetected: false, installGuideUrl: 'https://github.com/VirtualDrivers/Virtual-Display-Driver/releases',
      installGuidanceUrl: 'https://github.com/VirtualDrivers/Virtual-Display-Driver/releases',
      physicalCount: 2, virtualCount: managed.length, driverState, managedMonitorIds: managed,
      presets: ['1280x720@60', '1920x1080@60', '2560x1440@60', '3840x2160@60'], canAdd: driverState === 'ready', canRemove: managed.length > 0,
    };
  }
  function countVdd(v) {
    v.virtualCount = v.managedMonitorIds.length;
    v.displayCount = v.physicalCount + v.virtualCount;
    v.canAdd = v.driverState === 'ready' && v.virtualCount < 4;
    v.canRemove = v.virtualCount > 0 && v.displayCount > 1;
  }
  function readStoredUac() {
    try {
      const raw = localStorage.getItem(UKEY);
      if (raw === '0') return false;
      if (raw === '1') return true;
    } catch (e) { /* 무시 */ }
    return null;
  }
  function writeStoredUac(enabled) {
    try { localStorage.setItem(UKEY, enabled ? '1' : '0'); } catch (e) { /* 무시 */ }
  }
  const serviceSystem = P.get('noservice') !== '1' && P.get('service') !== 'user';
  const tsUnattendedParam = P.get('tsunattended');
  const validTsStates = ['enabled', 'enabledByPolicy', 'disabled', 'blockedByPolicy', 'unavailable'];
  const initialTsUnattended = validTsStates.includes(tsUnattendedParam)
    ? tsUnattendedParam
    : (scenario === 'error' ? 'unavailable' : 'enabled');
  const initialPreLogin = serviceSystem && P.get('prelogin') === '1';
  const initialPin = scenario === 'stress' || P.get('pin') === '1' || initialPreLogin;
  const initPrefs = loadPrefs();
  // The number of the preferences only grows while the app runs. It is not stored, and one that a window sends is ignored.
  let prefsRevision = 1;
  initPrefs.revision = prefsRevision;
  const HOST_OPTIONS = ['shareClipboardToViewer', 'autoCreateVddOnHeadless', 'allowRemoteVddControl', 'cleanupTempVddOnDisconnect'];
  const uacParam = P.get('uac');
  const storedUac = readStoredUac();
  const initialAllowUac = serviceSystem && (
    uacParam === '0' ? false
      : uacParam === '1' ? true
        : storedUac !== null ? storedUac
          : initialPreLogin ? true
            : initPrefs.allowUacControl === true
  );
  if (serviceSystem) initPrefs.allowUacControl = initialAllowUac;
  const initialDisarm = P.has('disarm') && Number(P.get('disarm')) > 0 ? nowSeconds() + Number(P.get('disarm')) : null;
  const initialTotp = P.get('totp') === '1';
  const initialAuthMode = ['pinOnly', 'totpOnly', 'pinAndTotp'].includes(P.get('authMode'))
    ? P.get('authMode')
    : (initialTotp ? 'pinAndTotp' : 'pinOnly');
  let nextLogId = 20;
  // v1.3.1: PC별 묶음 확인용 — PARENTS-PC(tailnet 목록에 있는 PC 라 차단·해제까지 실제로 동작) 는 접속 기록 3건(IP 2종 → 'IP 변경' 배지) + 실패 기록 2건,
  // peerId 가 빈 로컬 정책 기록('이 PC')은 묶이지 않는 평면 행으로 남습니다.
  let securityLog = [
    { id: 11, tsUnix: nowSeconds() - 180, bucket: 'access', event: 'sessionAccepted', peerId: 'rP5m2DCNTRL', peerName: 'PARENTS-PC', peerIp: '100.115.60.33', detail: 'pin', count: 1 },
    { id: 12, tsUnix: nowSeconds() - 3900, bucket: 'access', event: 'sessionEnded', peerId: 'rP5m2DCNTRL', peerName: 'PARENTS-PC', peerIp: '100.115.60.33', detail: '', count: 1 },
    { id: 13, tsUnix: nowSeconds() - 90000, bucket: 'access', event: 'sessionAccepted', peerId: 'rP5m2DCNTRL', peerName: 'PARENTS-PC', peerIp: '100.115.60.21', detail: 'approval', count: 1 },
    { id: 14, tsUnix: nowSeconds() - 2400, lastSeenUnix: nowSeconds() - 2340, bucket: 'alert', event: 'authFailed', peerId: 'rP5m2DCNTRL', peerName: 'PARENTS-PC', peerIp: '100.115.60.33', detail: 'pin', count: 2 },
    { id: 15, tsUnix: nowSeconds() - 90300, bucket: 'alert', event: 'rateLimited', peerId: 'rP5m2DCNTRL', peerName: 'PARENTS-PC', peerIp: '100.115.60.21', detail: '', count: 1 },
    { id: 6, tsUnix: nowSeconds() - 9000, bucket: 'access', event: 'totpDisabled', peerId: '', peerName: '이 PC', peerIp: '127.0.0.1', detail: '', count: 1 },
    { id: 1, tsUnix: nowSeconds() - 420, bucket: 'access', event: 'sessionAccepted', peerId: 'nT7kQ2CNTRL', peerName: 'OFFICE-DESKTOP', peerIp: '100.101.24.17', detail: 'control', count: 1 },
    { id: 2, tsUnix: nowSeconds() - 1800, bucket: 'access', event: 'peerViewOnlyChanged', peerId: 'hT0v8CCNTRL', peerName: 'MEDIA-HTPC', peerIp: '100.72.9.201', detail: 'enabled', count: 1 },
    { id: 3, tsUnix: nowSeconds() - 5400, bucket: 'access', event: 'hostOptionsChanged', peerId: '', peerName: '이 PC', peerIp: '127.0.0.1', detail: 'ghostPointerEnabled', count: 1 },
    { id: 4, tsUnix: nowSeconds() - 2700, bucket: 'alert', event: 'authFailed', peerId: 'pL3x9ACNTRL', peerName: 'STUDY-LAPTOP', peerIp: '100.88.142.5', detail: 'pin', count: 3 },
    { id: 5, tsUnix: nowSeconds() - 7200, bucket: 'alert', event: 'blockedPeer', peerId: 'oN1w4ECNTRL', peerName: 'OLD-WIN10-NAS', peerIp: '100.67.3.90', detail: '', count: 2 },
  ];
  const diagEntries = [
    { tsUnix: nowSeconds() - 5400, source: 'capture', stage: 'mf_h264_probe', win32: null, count: 1, rawCode: 'role=service_worker stage=mf_h264_probe auto_recovered=true failures=0/2' },
    { tsUnix: nowSeconds() - 900, source: 'service', stage: 'ipc_pipe_ready', win32: null, count: 1, rawCode: 'role=service_worker stage=ipc_pipe_ready transport=named_pipe status=ok' },
  ];
  let otcList = [
    { id: 'otc-sample-1', code: 'K7M9-4X2P', hint: 'K7M9-••••', viewOnly: true, createdAtUnix: nowSeconds() - 120, expiresAtUnix: nowSeconds() + 7080 },
  ];
  let otcSeq = 2;
  const OTC_ALPHABET = '23456789ABCDEFGHJKLMNPQRSTUVWXYZ';
  const BASE32_ALPHABET = 'ABCDEFGHIJKLMNOPQRSTUVWXYZ234567';
  const genOtc = () => {
    const b = new Uint8Array(8);
    window.crypto.getRandomValues(b);
    let a = '', c = '';
    for (let i = 0; i < 4; i++) { a += OTC_ALPHABET[b[i] & 31]; c += OTC_ALPHABET[b[i + 4] & 31]; }
    return a + '-' + c;
  };
  // Same markup as the service, but the pattern only looks like a QR code: it cannot be scanned.
  function mockQrSvg(text) {
    const side = 37, size = side + 8;
    let seed = 2166136261, path = '';
    for (const c of text) seed = Math.imul(seed ^ c.charCodeAt(0), 16777619);
    const noise = () => { seed ^= seed << 13; seed ^= seed >>> 17; seed ^= seed << 5; return (seed & 1) === 1; };
    const dark = (x, y) => {
      for (const [cx, cy, r] of [[3, 3, 3], [side - 4, 3, 3], [3, side - 4, 3], [side - 7, side - 7, 2]]) {
        const d = Math.max(Math.abs(x - cx), Math.abs(y - cy));
        if (d <= (r === 3 ? 4 : 2)) return r === 3 ? d <= 1 || d === 3 : d !== 1;
      }
      return x === 6 || y === 6 ? (x + y) % 2 === 0 : noise();
    };
    for (let y = 0; y < side; y++) for (let x = 0; x < side; x++) if (dark(x, y)) path += 'M' + (x + 4) + ' ' + (y + 4) + 'h1v1h-1z';
    return '<svg xmlns="http://www.w3.org/2000/svg" width="' + size * 8 + '" height="' + size * 8 + '" viewBox="0 0 ' + size + ' ' + size + '" shape-rendering="crispEdges"><rect width="100%" height="100%" fill="white"/><path fill="black" d="' + path + '"/></svg>';
  }
  const genBase32 = () => {
    const b = new Uint8Array(32);
    window.crypto.getRandomValues(b);
    let out = '';
    for (let i = 0; i < 32; i++) out += BASE32_ALPHABET[b[i] & 31];
    return out;
  };
  const pruneOtc = () => {
    const now = nowSeconds();
    otcList = otcList.filter((item) => item.expiresAtUnix > now);
    return otcList;
  };
  const otcSummaries = () => pruneOtc().map(({ id, hint, viewOnly, createdAtUnix, expiresAtUnix }) => ({ id, hint, viewOnly, createdAtUnix, expiresAtUnix }));
  const camelAuthMode = (m) => {
    const k = String(m || '').replace(/[\s_-]+/g, '').toLowerCase();
    if (k === 'totponly' || k === 'otponly') return 'totpOnly';
    if (k === 'pinandtotp' || k === 'pinandotp' || k === 'pin+otp') return 'pinAndTotp';
    if (k === 'pinonly') return 'pinOnly';
    throw 'unknown variant `' + m + '`, expected one of `pinOnly`, `totpOnly`, `pinAndTotp`';
  };
  const pushSecurityLog = (entry) => {
    securityLog.unshift(Object.assign({ id: nextLogId++, tsUnix: nowSeconds(), bucket: 'access', event: 'event', peerId: '', peerName: '이 PC', peerIp: '127.0.0.1', detail: '', count: 1 }, entry));
    if (securityLog.length > 50) securityLog.length = 50;
  };

  const state = {
    tailnet: {
      installed: true, running: scenario !== 'error', tailnetName: 'shrimp-home.ts.net', selfIp: P.get('selfip') || '100.94.7.12', selfHostName: 'MY-DESKTOP',
      tagDnsSuffix: 'shrimp-home.ts.net',
      peers: scenario === 'empty' ? [] : scenario === 'stress' ? stressPeers() : basePeers(),
      warning: scenario === 'error' ? 'tailscale.exe status 응답 없음 (exit 1). 12분 전 목록을 표시합니다.' : null,
    },
    host: {
      allowUacControl: initialAllowUac,
      uacControlReady: initialAllowUac,
      allowHostCurtain: initPrefs.allowHostCurtain === true,
      allowHevc: serviceSystem && initPrefs.allowHevc === true,
      ...Object.fromEntries(HOST_OPTIONS.map((option) => [option, initPrefs[option]])),
      preLoginAccessEnabled: initialPreLogin,
      settingsScope: initialPreLogin ? 'admin' : 'user',
      ...(P.get('adminhost') === '1' ? { settingsScope: 'admin', optionsNeedConfirmation: true } : null),
      tailscaleUnattended: initialTsUnattended,
      enabled: scenario !== 'empty' || initialPreLogin, bindIp: '100.94.7.12', port: 41730, requireApprovalPopup: !initialPin,
      unattendedPinConfigured: initialPin, hostFingerprintSha256: '4C:9E:21:B7:0D:5A:E3:11:6F:A0:28:D4:91:0C:7B:E2:44:5A:D8:16:2B:90:4E:11:C7:AF:63:D0:C4:5D:E8:20',
      firewallRuleActive: scenario !== 'empty' && scenario !== 'error',
      autoLockOnDisconnect: P.get('autolock') === '1',
      hostDisarmAtUnix: initialDisarm,
      allowGhostPointer: P.get('ghostPointer') !== '0',
      totpStatus: { configured: initialTotp, mode: initialAuthMode, updatedAtUnix: initialTotp ? nowSeconds() - 3600 : null },
      oneTimeCodeCount: 1,
      settingsAccess: {
        support: 'supported',
        gate: { state: 'allowed' },
        policy: { schemaVersion: 1, revision: 0, remote: 'allowAll', local: 'off' },
        // SettingsAccessSnapshot in crates/protocol leaves these two out when they are false. JSON leaves out what is undefined.
        localAuthSupported: serviceSystem || undefined,
        leaseActive: undefined,
        hostUnix: nowSeconds(),
      },
    },
    service: { runningAsSystem: serviceSystem, serviceRuns: serviceSystem, activeSessionId: 1, activeDesktop: 'default', sasPolicyEnabled: false, pipeName: '\\\\.\\pipe\\TailnetDeskSvcV1', version: '1.4.4' },
    virtualDisplay: vddStatus(),
    hardwareEncoder: {
      mfH264Available: true, preferredVendor: 'NVIDIA', fallbackReason: null,
      // The app does not measure the GPU state and leaves it out. gpu=ok | limited: a backend that knows it.
      // gpu=unwatched: an older backend that sent "allowed" without watching the GPU.
      ...(P.get('gpuRecovered') === '1' ? { autoRecovered: true } : {}),
      ...(P.get('gpu') === 'unwatched' ? { consecutiveFailures: 0, maxFailures: 0, gpuAllowed: true }
        : P.has('gpu') ? { consecutiveFailures: P.get('gpu') === 'limited' ? 2 : 0, maxFailures: 2, gpuAllowed: P.get('gpu') !== 'limited' } : {}),
    },
    prefs: initPrefs,
    approvals: [],
  };
  /* B2: 승인 팝업은 항상 켜짐 · PIN 이 있으면 무인 PIN 추가 (HostConfigDto.authModes) */
  let notReceiving = P.get('notreceiving'); // why nobody can connect: tailscale, identity, port, worker, other
  let unreadRule = P.get('fwrule') === 'unread'; // there is a firewall rule, but it cannot be recognized now
  if (unreadRule) state.host.firewallRuleActive = false;
  let hostSess = null; // The initial access snapshot also reads this session.
  function hostDto() {
    syncWeakenGate();
    state.host.authModes = ['hostApprovalPopup'].concat(state.host.unattendedPinConfigured ? ['unattendedPin'] : []);
    state.host.oneTimeCodeCount = pruneOtc().length;
    state.host.state = hostState();
    state.host.firewallRuleExists = state.host.firewallRuleActive || unreadRule;
    delete state.host.notReceiving; // left out when there is nothing to say
    if (state.host.enabled && notReceiving) state.host.notReceiving = notReceiving;
    return state.host;
  }
  // Every window hears of a change before the one that asked gets its answer.
  function toldHost() {
    const dto = hostDto();
    emit('tailnet://host-state-changed', JSON.parse(JSON.stringify(dto)));
    return dto;
  }
  /* The name of what the host shows: a new one with every change of its options, also when the time of the timer has passed. */
  let stateNumber = BigInt(Math.floor(Math.random() * 1e9)) << 30n, stateOf = '';
  function hostState() {
    const h = state.host;
    // Hosting would not start with a time that has passed.
    if (!h.enabled && h.hostDisarmAtUnix != null && h.hostDisarmAtUnix <= nowSeconds()) h.hostDisarmAtUnix = null;
    const now = JSON.stringify([h.enabled, h.preLoginAccessEnabled, h.allowUacControl, h.allowHostCurtain, h.allowHevc, h.autoLockOnDisconnect, h.allowGhostPointer,
      h.hostDisarmAtUnix, h.hostDisarmAtUnix != null && h.hostDisarmAtUnix <= nowSeconds(), ...HOST_OPTIONS.map((option) => h[option]), !!state.service?.runningAsSystem]);
    if (now !== stateOf) { stateOf = now; stateNumber += 1n; }
    return (state.service?.runningAsSystem ? 's' : 'a') + stateNumber;
  }
  /* ?adminhost=1: of the shared options, only secure-desktop control asks Windows for confirmation.
   * `TD.mock.uac` answers: 'yes' (after `uacMs`), 'no', 'unclear', 'lost' (changed, but nobody knows), or a promise of one. */
  async function confirmUacControl(shown) {
    if (!state.host.optionsNeedConfirmation) return '';
    TD.mock.uacAsked = (TD.mock.uacAsked || 0) + 1;
    await sleep(TD.mock.uacMs ?? 900);
    const answer = await (TD.mock.uac ?? P.get('uac') ?? 'yes');
    if (answer === 'no') throw '[td:prelogin.uacCancelled] UAC elevation cancelled';
    if (answer === 'unclear') throw '[td:prelogin.unclear] The option may have changed; check again';
    sameState(shown);
    return answer;
  }
  // The page names whose settings it shows: those of the service or of the app. The other one does not answer.
  function sameSide(fromService) {
    if (typeof fromService !== 'boolean') throw 'invalid args `fromService`: missing';
    if (fromService !== !!state.service?.runningAsSystem) throw '[td:settings.revisionConflict] The other host answers by now';
  }
  // Switching on is refused, and nothing is changed, unless the caller names what is there now.
  function sameState(shown) {
    if (shown === hostState()) return;
    emit('tailnet://host-state-changed', JSON.parse(JSON.stringify(hostDto())));
    throw '[td:host.stateChanged] The host settings are not the ones that were shown';
  }
  hostDto();

  /* ---------- 이벤트 ---------- */
  const subs = new Map();
  let transferSeq = 0;
  function emitTransfer(payload, seq = transferSeq + 1) {
    transferSeq = Math.max(transferSeq, seq);
    emit('tailnet://clipboard-transferred', { ...payload, transferSeq: seq });
  }
  function windowPrefs() {
    const sid = P.get('sessionId');
    if (!sid) return state.prefs;
    const sync = readSessions()[sid]?.clipboardAutoSync;
    return { ...state.prefs, fileReceiveDir: null, clipboardAutoSync: sync ?? state.prefs.clipboardAutoSync };
  }
  // Every window hears it, so it leaves the folder out.
  function emitPrefs() { emit('tailnet://ui-preferences-changed', JSON.parse(JSON.stringify({ ...state.prefs, fileReceiveDir: null }))); }
  function emitClipboardSync(sessionId, enabled) {
    emit('tailnet://clipboard-sync-changed', { sessionId, enabled });
  }
  function emit(event, payload) {
    // stateepoch=0: like the real app, which tells the display epoch only with get_session_info and desktop-state
    if (event === 'tailnet://session-state' && P.get('stateepoch') === '0') payload = { ...payload, epoch: undefined };
    (subs.get(event) || []).slice().forEach((cb) => { try { cb(payload); } catch (e) { console.error(e); } });
  }
  function listen(event, cb) {
    if (!subs.has(event)) subs.set(event, []);
    subs.get(event).push(cb);
    return Promise.resolve(() => { const a = subs.get(event); const i = a.indexOf(cb); if (i >= 0) a.splice(i, 1); });
  }
  // Also observes desktop changes sent by a separate mock viewer window.
  listen('tailnet://session-state', onRememberSession);

  /* ---------- 세션 저장소 (창 간 공유) ---------- */
  function readSessions() { try { return TD.parseJSON(localStorage.getItem(SKEY) || '{}'); } catch (e) { return {}; } }
  function writeSessions(s) { try { localStorage.setItem(SKEY, JSON.stringify(s)); } catch (e) { /* 무시 */ } }
  function saveSession(info) { const s = readSessions(); s[info.sessionId] = info; writeSessions(s); }
  window.addEventListener('storage', (e) => {
    if (e.key !== SKEY) return;
    const before = TD.parseJSON(e.oldValue || '{}'), after = TD.parseJSON(e.newValue || '{}');
    for (const [id, info] of Object.entries(after)) {
      const b = before[id];
      if (b && b.monitors.length > info.monitors.length) dropLostScreens(info);
      if (b && b.clipboardAutoSync !== info.clipboardAutoSync && typeof info.clipboardAutoSync === 'boolean') {
        emitClipboardSync(id, info.clipboardAutoSync);
      }
      if (!b || b.state !== info.state || b.viewOnly !== info.viewOnly || b.activeMonitorId !== info.activeMonitorId || b.activeDesktop !== info.activeDesktop || b.reconnectAttempt !== info.reconnectAttempt
        || b.hevcLocked !== info.hevcLocked || b.videoCodecPreference !== info.videoCodecPreference || b.quality !== info.quality || b.targetFps !== info.targetFps
        || b.displayState !== info.displayState || b.uipiBlocked !== info.uipiBlocked || JSON.stringify(b.monitors) !== JSON.stringify(info.monitors)
        || !!b.privacyPaused !== !!info.privacyPaused || !!b.hostCurtainActive !== !!info.hostCurtainActive || !!b.canHostCurtain !== !!info.canHostCurtain) emit('tailnet://session-state', project(info));
      // Another window of this session changed the shields. Mirror the dedicated events here.
      if (b && (!!b.hostCurtainActive !== !!info.hostCurtainActive || !!b.canHostCurtain !== !!info.canHostCurtain)) emitCurtain(info, info.hostCurtainReason || null);
      if (b && !!b.privacyPaused !== !!info.privacyPaused) emit('tailnet://host-privacy-changed', { sessionId: id, paused: !!info.privacyPaused, epoch: info.privacyEpoch || 0 });
    }
  });
  // Like AppState::viewers: a session that is reconnecting still holds its PC and its place.
  const isLive = (info) => ['connected', 'reconnecting'].includes(info?.state);
  function sessionFromParams(sessionId) {
    // 뷰어 창을 직접 연 경우(?peer=...) 세션을 복원
    const pid = P.get('peer') || 'nT7kQ2CNTRL';
    const p = state.tailnet.peers.find((x) => x.peerId === pid) || basePeers().find((x) => x.peerId === pid) || basePeers()[0];
    return makeSession(sessionId, p, P.get('viewOnly') === '1');
  }
  function makeSession(sessionId, p, viewOnly, hevc = P.get('hevc') === '1', requestedQuality) {
    const quality = QUALITY_FPS.has(requestedQuality) ? requestedQuality : state.prefs.defaultQuality || 'auto';
    const mons = (PEER_MONS[p.peerId] || ['m1', 'm2']).map((k) => Object.assign({}, MON[k]));
    const count = P.get('monitors');
    if (/^[0-9]$/.test(count) && mons.length) {
      mons.splice(Number(count));
      while (mons.length < Number(count)) {
        const last = mons.at(-1);
        mons.push({ ...MON.m1, id: mons.length + 1, originX: last.originX + last.width, isPrimary: false });
      }
    }
    const capabilities = ['dirtyRectBgra', 'dirtyRectZlib', 'clipboardText', 'multiMonitor', 'multiMonitorStream', 'fileTransfer'].concat(P.get('sas') === '1' ? ['sendSas'] : []);
    if (P.get('desktopState') !== '0') capabilities.push('desktopState');
    if (P.get('edgeSnap') !== '0' && capabilities.includes('desktopState')) capabilities.push('suppressEdgeSnap');
    if (P.get('oldFiles') !== '1' && capabilities.includes('desktopState')) capabilities.push('hostFilePicker', 'remoteFileReveal', 'remoteFileHandoff');
    if (P.get('actions') !== '0') capabilities.push('quickActionChord');
    if (P.get('windowMove') !== '0' && capabilities.includes('desktopState')) {
      capabilities.push('moveWindow');
      if (P.get('windowMove') !== 'legacy') capabilities.push('moveForegroundWindow');
    }
    if (supportsRemember) capabilities.push('rememberDevice');
    // v1.1.0 (계약 §2.1): displayMode 는 desktopState + multiMonitorStream 이 있어야, 두 가리기는 desktopState 가 있어야 협상
    if (capabilities.includes('desktopState')) {
      if (P.get('displayMode') !== '0') capabilities.push('displayMode');
      if (P.get('curtain') !== 'legacy') capabilities.push('hostCurtain', 'hostPrivacyPause');
      if (hevc) capabilities.push('videoHevc');
      capabilities.push('ghostPointer', 'totpOtc');
    }
    if (P.get('hostCursorState') !== '0') capabilities.push('hostCursorState');
    const reason = P.get('remotevdd') || 'notInstalled';
    const remote = reason === '1' && !viewOnly;
    return {
      capabilities, sessionId, peerId: p.peerId, peerName: p.hostName, peerIp: p.tailscaleIp, state: 'connected', viewOnly: !!viewOnly, quality, targetFps: QUALITY_FPS.get(quality),
      activeMonitorId: mons.length ? mons[0].id : null, monitors: mons, activeDesktop: p.screenLocked ? 'winlogon' : 'default',
      clipboardAutoSync: state.prefs.clipboardAutoSync,
      // §11.3 SessionInfoDto 확장
      displayState: mons.length ? 'ready' : 'waitingDisplay', uipiBlocked: false, canAddVirtualDisplay: remote, canRemoveVirtualDisplay: remote, managedVirtualIds: [], epoch: 1,
      vddUnavailableReason: remote ? null : reason,
      // v1.1.0 SessionInfoDto 확장
      isHost: false, privacyPaused: false, hostCurtainActive: false, canHostCurtain: curtainAllowed(), hostCurtainReason: curtainAllowed() ? null : curtainBlock(),
      // v1.2 Plan A SessionInfoDto 확장
      videoCodecPreference: 'auto', hevcLocked: false,
      // v1.3 SessionInfoDto 확장
      ghostPointerEnabled: P.get('ghostPointer') !== '0' && state.host.allowGhostPointer !== false,
    };
  }
  /* 원격 호스트의 '호스트 화면 가리기 허용' — ?hostCurtain=1|0 이 없으면 이 PC 의 설정을 그대로 비춤(같은 브라우저의 루프백 미리보기) */
  function curtainAllowed() {
    if (P.get('curtain') === 'unsupported') return false;
    const forced = P.get('hostCurtain');
    return forced === '1' ? true : forced === '0' ? false : state.prefs.allowHostCurtain === true;
  }
  const curtainBlock = () => (P.get('curtain') === 'unsupported' ? 'unsupportedOs' : 'disabledByHost');
  function emitCurtain(info, reason) {
    emit('tailnet://host-curtain-changed', { sessionId: info.sessionId, active: !!info.hostCurtainActive, allowed: !!info.canHostCurtain, reason: reason || null });
  }
  function getSession(id) {
    const s = readSessions();
    if (s[id]) return s[id];
    if (id && /^sess-/.test(id) && TD.params().get('sessionId') === id) { const info = sessionFromParams(id); saveSession(info); return info; }
    return null;
  }
  function updateSession(id, patch) {
    const s = readSessions();
    if (!s[id]) return null;
    Object.assign(s[id], patch);
    writeSessions(s);
    emit('tailnet://session-state', project(s[id]));
    return s[id];
  }

  /* ---------- 창 단위 모니터 레지스트리 (§10.5 viewer-<sessionId>-w<n> · 창마다 1~4개 · 창 간 서로소 · 앱 전체 6창) ---------- */
  function readWins() { try { const w = TD.parseJSON(localStorage.getItem(WKEY) || '{}'); return w && typeof w === 'object' ? w : {}; } catch (e) { return {}; } }
  function writeWins(w) { try { localStorage.setItem(WKEY, JSON.stringify(w)); } catch (e) { /* 무시 */ } }
  const regOf = (all, sid) => { const r = all[sid]; return r && r.wins ? r : { seq: 0, wins: {} }; };
  const unionOf = (r) => Object.values(r.wins).reduce((a, ids) => a.concat(ids), []);
  function openIds(sessionId) { return unionOf(regOf(readWins(), sessionId)); }
  function winsOf(sessionId) { return Object.assign({}, regOf(readWins(), sessionId).wins); }
  const ownerOf = (r, mid) => Object.keys(r.wins).find((w) => r.wins[w].includes(mid)) || null;
  function saveReg(sessionId, r, notifySelf = true) {
    const all = readWins();
    if (Object.keys(r.wins).length) all[sessionId] = r; else delete all[sessionId];
    writeWins(all);
    if (notifySelf) emit('tailnet://active-monitors', { sessionId, monitorIds: unionOf(r), cause: 'applied' });
  }
  function totalWindows() { return Object.values(readWins()).reduce((a, r) => a + Object.keys((r && r.wins) || {}).length, 0); }
  /* Like reconcile_layout: a window that lost its last monitor closes while another one still shows something.
   * If none does, the oldest one takes a monitor that is left. Returns the closed windows. */
  function settleWindows(r, monitors) {
    const labels = Object.keys(r.wins).sort((a, b) => Number(a.slice(1)) - Number(b.slice(1)));
    const keep = labels.find((w) => r.wins[w].length) || labels[0];
    const closed = labels.filter((w) => w !== keep && !r.wins[w].length);
    for (const w of closed) delete r.wins[w];
    if (keep && !r.wins[keep].length && monitors.length) r.wins[keep] = [monitors[0].id];
    return closed;
  }
  const winName = (sessionId, w) => 'viewer-' + sessionId + '-' + w;
  function closeNamed(name) { try { const x = window.open('', name); if (x && x !== window) x.close(); } catch (e) { /* 무시 */ } }
  /* 이 페이지(뷰어 창)의 레이블: URL win= → 직접 연 창은 get_session_info 에서 등록 */
  function myLabel(sessionId) {
    if (P.get('sessionId') !== sessionId) return null;
    const r = regOf(readWins(), sessionId);
    const want = TD.mock && TD.mock._label ? TD.mock._label : P.get('win');
    if (want) return r.wins[want] ? want : null;
    return ownerOf(r, Number(P.get('monitorId')));
  }
  function project(info, monitorId) {
    if (!info) return null;
    const o = JSON.parse(JSON.stringify(info));
    delete o.clipboardAutoSync;
    delete o.modeState; delete o.privacyEpoch; // mock 내부 상태
    if (Number.isInteger(monitorId) && o.monitors.some((m) => m.id === monitorId)) o.activeMonitorId = monitorId;
    o.openMonitorIds = openIds(info.sessionId);
    const me = myLabel(info.sessionId);
    o.windowMonitors = me ? winsOf(info.sessionId)[me].slice() : [];
    if (o.windowMonitors.length && !o.windowMonitors.includes(o.activeMonitorId)) o.activeMonitorId = o.windowMonitors[0];
    o.reconnectAttempt = o.reconnectAttempt || 0;
    o.reconnectMax = o.reconnectMax || 0;
    return o;
  }
  window.addEventListener('storage', (e) => {
    if (e.key === WKEY) {
      const before = TD.parseJSON(e.oldValue || '{}'), after = TD.parseJSON(e.newValue || '{}');
      for (const id of new Set(Object.keys(before).concat(Object.keys(after)))) {
        if (JSON.stringify(regOf(before, id).wins) !== JSON.stringify(regOf(after, id).wins)) emit('tailnet://active-monitors', { sessionId: id, monitorIds: unionOf(regOf(after, id)), cause: 'applied' });
        // The last window of a session is gone. A reload registers it again, a closed one never does.
        if (!viewerId && before[id] && !after[id]) setTimeout(() => {
          if (!Object.keys(winsOf(id)).length && isLive(readSessions()[id])) handlers.disconnect_session({ sessionId: id });
        }, WINDOW_GRACE_MS);
      }
    } else if (e.key === ACTION_STORE) {
      emit('tailnet://quick-actions-changed', { shared: true });
    } else if (e.key?.startsWith(ACTION_KEY)) {
      emit('tailnet://quick-actions-changed', { peerId: e.key.slice(ACTION_KEY.length) });
    } else if (e.key === PKEY) {
      // 다른 창이 설정을 바꿈 → 실제 백엔드처럼 전 창에 ui-preferences-changed 브로드캐스트
      const before = hostState();
      state.prefs = loadPrefs();
      state.prefs.revision = ++prefsRevision;
      for (const option of HOST_OPTIONS) state.host[option] = state.prefs[option];
      state.host.allowHostCurtain = state.prefs.allowHostCurtain === true;
      state.host.allowHevc = serviceSystem && state.prefs.allowHevc === true;
      emitPrefs();
      if (hostState() !== before) toldHost();
    }
  });

  /* ---------- 파일 전송 시뮬레이션 ---------- */
  let hostAuth = 'approval'; // 그 세션이 들어온 방식: approval · pin · remembered (DTO 에는 없는 값)
  const transfers = new Map();
  const connecting = new Map(); // peerId → { cancelled } (§11.2 cancel_connect)
  const viewerId = P.get('sessionId');
  let tSeq = 1;
  function emitProgress(t) {
    const { timer, fail, ...progress } = t;
    emit('tailnet://file-progress', progress);
    if (t.sessionId !== viewerId) return;
    emit('tailnet://file-transfer-updated', progress);
  }
  const mockFileSize = name => /\.zip$/i.test(name) ? 186 * 1024 * 1024 : 12 * 1024 * 1024 + (name.length * 77777);
  function startFileSend(sessionId, fileName) {
    const t = { transferId: 'tx-' + (tSeq++), sessionId, isHost: false, direction: 'send', fileName, bytesSent: 0, totalBytes: mockFileSize(fileName), bytesPerSec: 0, state: 'transferring', savedName: null, error: null, pathCopied: false };
    if (transfers.size >= 64) transfers.delete(transfers.keys().next().value);
    transfers.set(t.transferId, Object.assign({ fail: /fail/i.test(fileName), copyPath: !!state.prefs.autoCopySentFilePath }, t));
    setTimeout(() => fileTick(t.transferId), 150);
    return t;
  }

  // Keep only validated basenames in this window. Never persist clipboard fixtures or grants.
  let copiedNames = [], copiedError = null, copiedGrant = null, blockedDesktopEpoch = null;
  const copiedChanged = '[td:clipboardFiles.changed] Preview the files again';
  function validCopiedName(name) {
    if (typeof name !== 'string' || !name.trim() || name.length > 255 || [...name].length > 200
      || /[\\/:*?"<>|\p{Cc}\p{Cs}\u202a-\u202e\u2066-\u2069]|\.\.|[. ]$/u.test(name)) return false;
    const stem = name.split('.')[0].replace(/ +$/, '');
    return !/^(CON|PRN|AUX|NUL|CONIN\$|CONOUT\$|(?:COM|LPT)[1-9¹²³])$/i.test(stem);
  }
  function simulateCopiedFiles(files) {
    copiedGrant = null;
    copiedNames = [];
    copiedError = null;
    if (files == null) return;
    if (Array.isArray(files) && files.length > 8) copiedError = '[td:clipboardFiles.limit] Copy up to eight files';
    else {
      const names = Array.isArray(files) ? Array.from(files) : null;
      if (names && names.every(validCopiedName)) copiedNames = names;
      else copiedError = '[td:clipboardFiles.unsupported] Copy local files only';
    }
  }
  function canSendCopied(info) {
    return info?.state === 'connected' && !info.isHost && !info.viewOnly && !info.privacyPaused
      && info.activeDesktop === 'default' && info.displayState === 'ready' && !info.uipiBlocked
      && info.capabilities?.includes('fileTransfer');
  }
  function copiedOwner(sessionId) {
    const info = readSessions()[sessionId], label = myLabel(sessionId);
    if (!label || info?.sessionId !== sessionId || !canSendCopied(info) || info.epoch === blockedDesktopEpoch) throw copiedChanged;
    return { sessionId, label, peerId: info.peerId, epoch: info.epoch, privacyEpoch: info.privacyEpoch };
  }
  listen('tailnet://session-state', info => {
    if (copiedGrant && info.sessionId === copiedGrant.sessionId && !canSendCopied(info)) copiedGrant = null;
  });
  listen('tailnet://desktop-state', info => {
    if (info.sessionId !== viewerId) return;
    blockedDesktopEpoch = info.controllable ? null : info.epoch;
    if (!info.controllable) copiedGrant = null;
  });
  listen('tailnet://active-monitors', ({ sessionId }) => {
    if (copiedGrant && sessionId === viewerId && myLabel(sessionId) !== copiedGrant.label) copiedGrant = null;
  });
  listen('tailnet://clipboard-transferred', () => simulateCopiedFiles([]));
  window.addEventListener('pagehide', () => simulateCopiedFiles([]));

  // The app stops the transfers of a connection that was lost, ended or paused.
  function endTransfers(sessionId) {
    for (const [transferId, t] of transfers) if (t.sessionId === sessionId) handlers.cancel_file_transfer({ transferId });
  }
  function fileTick(id) {
    const t = transfers.get(id); if (!t || t.state !== 'transferring') return;
    // The app cancels the transfers of a connection that was lost or ended.
    if (!t.isHost && getSession(t.sessionId)?.state !== 'connected') { handlers.cancel_file_transfer({ transferId: id }); return; }
    const step = Math.max(1, Math.round(t.totalBytes / 14));
    t.bytesSent = Math.min(t.totalBytes, t.bytesSent + step);
    t.bytesPerSec = 42 * 1024 * 1024 + Math.round(Math.random() * 4e6);
    if (t.fail && t.bytesSent > t.totalBytes * 0.5) { t.state = 'failed'; t.error = '상대 PC 디스크 공간 부족'; t.bytesPerSec = 0; }
    else if (t.bytesSent >= t.totalBytes) { t.state = 'done'; t.savedName = t.fileName; t.bytesPerSec = 0; if (t.direction === 'send' && t.copyPath) t.pathCopied = true; }
    emitProgress(t);
    if (t.state === 'transferring') t.timer = setTimeout(() => fileTick(id), t.direction === 'receive' ? 160 : 110);
  }

  /* ---------- PIN 정책 (crates/tailnet PinCredential::from_pin 과 동일 규칙) ---------- */
  function pinError(pin) {
    if (!/^\d{6,12}$/.test(pin || '')) return 'invalid pin policy: 숫자 6~12자리';
    if (/^(\d)\1+$/.test(pin) || /^(\d\d)\1+$/.test(pin)) return 'invalid pin policy: 반복 숫자';
    const asc = '01234567890123', desc = '98765432109876';
    if (asc.includes(pin) || desc.includes(pin)) return 'invalid pin policy: 연속 숫자';
    return null;
  }

  /* ---------- 승인 요청 시뮬레이션 ---------- */
  let reqSeq = 1;
  function simulateApproval(viewOnly = false) {
    const req = { requestId: 'req-' + (reqSeq++), peerId: 'pL3x9ACNTRL', peerName: 'STUDY-LAPTOP', peerIp: '100.88.142.5', requestedAtUnix: Math.floor(Date.now() / 1000) };
    const { host } = deviceData(), policy = effectiveInbound(host, req.peerId);
    if (policy === 'blocked') return null; // 차단한 PC 의 요청은 승인 창까지 오지 않음
    req.canRemember = supportsRemember && host.enabled && policy === 'normal';
    req.viewOnly = !!viewOnly || host.peerRules.some(rule => currentRule(rule, req.peerId) && rule.viewOnlyOnly);
    state.approvals.push(req);
    emit('tailnet://approval-requested', req);
    return req;
  }
  if (P.get('approval') === '1') setTimeout(simulateApproval, 700);

  /* ---------- 원격 화면 생성기 (§8.2 바이너리) — v0.3: (세션, 모니터)마다 독립 화면 → 스플릿 창의 패널별 프레임 ---------- */
  const screens = new Map(); // `${sessionId}:${monitorId}` → MockScreen
  const lastInput = new Map(); // sessionId → 마지막 마우스가 있던 monitorId (키 입력 대상)
  class MockScreen {
    constructor(info) {
      this.info = info;
      this.canvas = document.createElement('canvas');
      this.ctx = this.canvas.getContext('2d', { willReadFrequently: true });
      this.seq = 0;
      this.cursor = { x: 0.62, y: 0.55 };
      this.text = '12월 업무 보고\n- 테일넷 원격 연결 확인 (' + info.peerName + ')\n- 듀얼 모니터 배율 점검\n- ';
      this.desktop = info.activeDesktop === 'winlogon' ? 'lock' : 'default';
      this.forceKey = true;
      this.lastSec = -1;
      this.progress = 0;
      this.lastProg = 0;
      this.dirty = [];
      this.setMonitor(info.activeMonitorId);
    }
    get mon() { return this.info.monitors.find((m) => m.id === this.monId) || this.info.monitors[0]; }
    setMonitor(id) { this.monId = id; const m = this.mon; this.canvas.width = m.width; this.canvas.height = m.height; this.forceKey = true; }
    markCursor() { const W = this.canvas.width, H = this.canvas.height; this.dirty.push([Math.round(this.cursor.x * W) - 4, Math.round(this.cursor.y * H) - 4, 34, 40]); }
    input(ev) {
      const W = this.canvas.width, H = this.canvas.height;
      if (ev.kind === 'mouseMove') { this.markCursor(); this.cursor = { x: ev.normX, y: ev.normY }; this.markCursor(); }
      else if (ev.kind === 'mouseButton' && ev.pressed && ev.button === 'left') {
        const px = this.cursor.x * W, py = this.cursor.y * H;
        if (this.desktop === 'login' && py > H * 0.55 && py < H * 0.68) this.setDesktop('default');
        else if (this.desktop === 'secure') this.setDesktop('default');
      } else if (ev.kind === 'key' && ev.pressed) {
        const ch = SC2CH[ev.scancode];
        if (this.desktop === 'login' && ev.scancode === 0x1c) this.setDesktop('default');
        else if (this.desktop === 'secure' && ev.scancode === 0x01) this.setDesktop('default');
        else if (this.desktop === 'default') {
          if (ev.scancode === 0x0e) this.text = this.text.slice(0, -1);
          else if (ev.scancode === 0x1c) this.text += '\n';
          else if (ch) this.text += ch;
          else return;
          if (this.text.length > 600) this.text = this.text.slice(-600);
          this.dirty.push(this.noteRect());
        }
      } else if (ev.kind === 'unicodeChar' && ev.pressed && this.desktop === 'default') { this.text += ev.ch; this.dirty.push(this.noteRect()); }
    }
    setDesktop(d) {
      this.desktop = d; this.forceKey = true;
      const desk = d === 'default' ? 'default' : 'winlogon';
      if (this.info.activeDesktop !== desk) { this.info.activeDesktop = desk; updateSession(this.info.sessionId, { activeDesktop: desk }); }
    }
    sas() { if (this.desktop === 'lock') this.setDesktop('login'); else if (this.desktop === 'default') this.setDesktop('secure'); }
    noteRect() { const W = this.canvas.width; return [Math.round(W * 0.16), Math.round(this.canvas.height * 0.08), Math.round(W * 0.46), Math.round(this.canvas.height * 0.42)]; }
    progRect() { const W = this.canvas.width, H = this.canvas.height; return [Math.round(W * 0.56), Math.round(H * 0.56), Math.round(W * 0.3), Math.round(H * 0.16)]; }
    clockRect() { const W = this.canvas.width, H = this.canvas.height; return [W - 150, H - 52, 150, 52]; }
    draw() {
      const c = this.ctx, W = this.canvas.width, H = this.canvas.height, m = this.mon, u = W / 1920;
      const now = new Date();
      const hh = String(now.getHours()).padStart(2, '0'), mm = String(now.getMinutes()).padStart(2, '0'), ss = String(now.getSeconds()).padStart(2, '0');
      if (this.desktop !== 'default') {
        const g = c.createRadialGradient(W * 0.3, H * 0.3, 10, W * 0.3, H * 0.3, W * 0.9);
        g.addColorStop(0, '#2c4f8f'); g.addColorStop(1, '#0b1530');
        c.fillStyle = g; c.fillRect(0, 0, W, H);
        c.fillStyle = '#fff'; c.textBaseline = 'alphabetic';
        if (this.desktop === 'lock') {
          c.font = '300 ' + Math.round(130 * u) + 'px "Segoe UI", sans-serif'; c.fillText(hh + ':' + mm, 90 * u, H - 230 * u);
          c.font = Math.round(32 * u) + 'px "Segoe UI", "Malgun Gothic", sans-serif'; c.fillText((now.getMonth() + 1) + '월 ' + now.getDate() + '일', 96 * u, H - 180 * u);
          c.font = Math.round(20 * u) + 'px "Segoe UI", "Malgun Gothic", sans-serif'; c.textAlign = 'center'; c.fillText('Ctrl + Alt + Del 을 눌러 잠금 해제', W / 2, H - 50 * u); c.textAlign = 'left';
        } else if (this.desktop === 'login') {
          c.fillStyle = '#9fb0c8'; c.beginPath(); c.arc(W / 2, H * 0.36, 80 * u, 0, Math.PI * 2); c.fill();
          c.fillStyle = '#fff'; c.textAlign = 'center'; c.font = Math.round(30 * u) + 'px "Segoe UI", sans-serif'; c.fillText('user', W / 2, H * 0.5);
          c.fillStyle = 'rgba(255,255,255,.92)'; c.fillRect(W / 2 - 160 * u, H * 0.56, 320 * u, 44 * u);
          c.fillStyle = '#222'; c.font = Math.round(22 * u) + 'px "Segoe UI", sans-serif'; c.fillText('••••••••   → Enter', W / 2, H * 0.56 + 30 * u); c.textAlign = 'left';
        } else {
          c.textAlign = 'center'; c.font = Math.round(26 * u) + 'px "Segoe UI", "Malgun Gothic", sans-serif';
          ['잠금', '사용자 전환', '로그아웃', '작업 관리자'].forEach((t, i) => c.fillText(t, W / 2, H * 0.36 + i * 46 * u));
          c.font = Math.round(18 * u) + 'px "Segoe UI", "Malgun Gothic", sans-serif'; c.fillText('취소 (Esc)', W / 2, H * 0.36 + 230 * u); c.textAlign = 'left';
        }
      } else {
        const walls = { 1: ['#5d8ff0', '#142d73'], 2: ['#2fb1a3', '#0d2f3e'], 3: ['#3a404b', '#1a1d23'] };
        const wc = m.isVirtual ? walls[3] : walls[m.id] || walls[1];
        const g = c.createRadialGradient(W * 0.58, H * 0.55, 10, W * 0.58, H * 0.55, W * 0.75);
        g.addColorStop(0, wc[0]); g.addColorStop(1, wc[1]);
        c.fillStyle = g; c.fillRect(0, 0, W, H);
        if (m.isVirtual) { c.fillStyle = 'rgba(255,255,255,.16)'; c.font = '700 ' + Math.round(28 * u) + 'px "Segoe UI", sans-serif'; c.fillText('VIRTUAL DISPLAY', W - 330 * u, H - 100 * u); }
        // icons
        ['내 PC', '휴지통', '프로젝트'].forEach((t, i) => {
          c.fillStyle = ['#4f9ef0', '#c9d3df', '#f0b429'][i]; c.fillRect(30 * u, (30 + i * 110) * u, 56 * u, 48 * u);
          c.fillStyle = '#fff'; c.font = Math.round(15 * u) + 'px "Segoe UI", "Malgun Gothic", sans-serif'; c.textAlign = 'center'; c.fillText(t, 58 * u, (100 + i * 110) * u); c.textAlign = 'left';
        });
        // notepad
        const [nx, ny, nw, nh] = this.noteRect();
        c.fillStyle = 'rgba(0,0,0,.35)'; c.fillRect(nx + 6, ny + 8, nw, nh);
        c.fillStyle = '#fbfbfc'; c.fillRect(nx, ny, nw, nh);
        c.fillStyle = '#eef0f3'; c.fillRect(nx, ny, nw, 36 * u);
        c.fillStyle = '#222'; c.font = Math.round(15 * u) + 'px "Segoe UI", "Malgun Gothic", sans-serif'; c.fillText('업무 보고.txt - 메모장', nx + 14 * u, ny + 24 * u);
        c.font = Math.round(18 * u) + 'px "Cascadia Mono", Consolas, "Malgun Gothic", monospace';
        const lines = this.text.split('\n').slice(-12);
        lines.forEach((ln, i) => c.fillText(ln + (i === lines.length - 1 && now.getMilliseconds() < 500 ? '|' : ''), nx + 18 * u, ny + (70 + i * 28) * u, nw - 36 * u));
        // progress window
        const [px, py, pw, ph] = this.progRect();
        c.fillStyle = '#fbfbfc'; c.fillRect(px, py, pw, ph);
        c.fillStyle = '#222'; c.font = Math.round(16 * u) + 'px "Segoe UI", "Malgun Gothic", sans-serif'; c.fillText('파일 복사 중 · ' + Math.floor(this.progress) + '%', px + 18 * u, py + 40 * u);
        c.fillStyle = '#e3e6ea'; c.fillRect(px + 18 * u, py + 64 * u, pw - 36 * u, 14 * u);
        c.fillStyle = '#2f7fe0'; c.fillRect(px + 18 * u, py + 64 * u, (pw - 36 * u) * (this.progress / 100), 14 * u);
        // taskbar
        c.fillStyle = 'rgba(22,26,34,.92)'; c.fillRect(0, H - 52, W, 52);
        ['#3b8ff0', '#d8dde6', '#f0b429', '#3aa0ff', '#6cc3f5'].forEach((col, i) => { c.fillStyle = col; c.fillRect(W / 2 - 120 + i * 50, H - 40, 28, 28); });
        c.fillStyle = '#e8ecf2'; c.font = '13px "Segoe UI", sans-serif'; c.textAlign = 'right'; c.fillText(hh + ':' + mm + ':' + ss, W - 16, H - 30); c.fillText(now.getFullYear() + '-' + String(now.getMonth() + 1).padStart(2, '0') + '-' + String(now.getDate()).padStart(2, '0'), W - 16, H - 12); c.textAlign = 'left';
      }
      // composited remote cursor
      const cx = Math.round(this.cursor.x * W), cy = Math.round(this.cursor.y * H);
      c.fillStyle = '#fff'; c.strokeStyle = '#000'; c.lineWidth = 1.5;
      c.beginPath(); c.moveTo(cx, cy); c.lineTo(cx, cy + 24); c.lineTo(cx + 7, cy + 18); c.lineTo(cx + 12, cy + 29); c.lineTo(cx + 16, cy + 27); c.lineTo(cx + 11, cy + 16); c.lineTo(cx + 19, cy + 16); c.closePath(); c.fill(); c.stroke();
    }
    async frame() {
      const t = performance.now(), W = this.canvas.width, H = this.canvas.height;
      const sec = Math.floor(Date.now() / 1000);
      if (sec !== this.lastSec) { this.lastSec = sec; this.dirty.push(this.clockRect()); if (this.desktop === 'default') this.dirty.push(this.noteRect()); }
      if (this.desktop === 'default' && t - this.lastProg > 33) { this.lastProg = t; this.progress = (this.progress + 0.4) % 100; this.dirty.push(this.progRect()); }
      if (!this.forceKey && !this.dirty.length) return new ArrayBuffer(0);
      this.draw();
      const key = this.forceKey;
      let rects = key ? [[0, 0, W, H]] : this.dirty.map(([x, y, w, h]) => {
        const x0 = Math.max(0, x), y0 = Math.max(0, y), x1 = Math.min(W, x + w), y1 = Math.min(H, y + h);
        return [x0, y0, x1 - x0, y1 - y0];
      }).filter((r) => r[2] > 0 && r[3] > 0);
      this.dirty = []; this.forceKey = false;
      const codec = key ? 1 : 2;
      const chunks = [];
      for (const [x, y, w, h] of rects) {
        const img = this.ctx.getImageData(x, y, w, h).data;
        const bgra = new Uint8Array(img.length);
        for (let i = 0; i < img.length; i += 4) { bgra[i] = img[i + 2]; bgra[i + 1] = img[i + 1]; bgra[i + 2] = img[i]; bgra[i + 3] = 255; }
        chunks.push(codec === 2 ? await deflate(bgra) : bgra);
      }
      return encodeFrame({ sequence: ++this.seq, monitorId: this.mon.id, width: W, height: H, timestampMs: Date.now(), codec, isKeyframe: key, rects, chunks });
    }
  }
  async function deflate(bytes) {
    const cs = new CompressionStream('deflate'); // zlib(RFC 1950) — Rust flate2 ZlibEncoder 와 동일 포맷
    const out = new Response(new Blob([bytes]).stream().pipeThrough(cs)).arrayBuffer();
    return new Uint8Array(await out);
  }
  function encodeFrame(f) {
    const total = f.chunks.reduce((a, c) => a + c.length, 0);
    const buf = new ArrayBuffer(34 + f.rects.length * 24 + total);
    const dv = new DataView(buf), u8 = new Uint8Array(buf);
    dv.setBigUint64(0, BigInt(f.sequence)); dv.setUint32(8, f.monitorId); dv.setUint32(12, f.width); dv.setUint32(16, f.height);
    dv.setBigUint64(20, BigInt(f.timestampMs)); dv.setUint8(28, f.codec); dv.setUint8(29, f.isKeyframe ? 1 : 0); dv.setUint32(30, f.rects.length);
    let off = 0, p = 34 + f.rects.length * 24;
    f.rects.forEach((r, i) => {
      const b = 34 + i * 24;
      dv.setUint32(b, r[0]); dv.setUint32(b + 4, r[1]); dv.setUint32(b + 8, r[2]); dv.setUint32(b + 12, r[3]); dv.setUint32(b + 16, off); dv.setUint32(b + 20, f.chunks[i].length);
      u8.set(f.chunks[i], p + off); off += f.chunks[i].length;
    });
    return buf;
  }
  /* 미리보기 입력 반영용 역매핑(US 배열 일부) */
  const SC2CH = {};
  '1234567890'.split('').forEach((ch, i) => { SC2CH[0x02 + i] = ch; });
  'qwertyuiop'.split('').forEach((ch, i) => { SC2CH[0x10 + i] = ch; });
  'asdfghjkl'.split('').forEach((ch, i) => { SC2CH[0x1e + i] = ch; });
  'zxcvbnm'.split('').forEach((ch, i) => { SC2CH[0x2c + i] = ch; });
  SC2CH[0x39] = ' '; SC2CH[0x33] = ','; SC2CH[0x34] = '.'; SC2CH[0x0c] = '-';

  /* 실제 백엔드처럼 변경분이 생기면 tailnet://frame-ready 를 즉시 발행 → 뷰어가 rAF 를 기다리지 않고 당김 */
  function notifyFrame(scr) {
    if (!scr || (!scr.dirty.length && !scr.forceKey)) return;
    const m = scr.mon;
    queueMicrotask(() => emit('tailnet://frame-ready', { sessionId: scr.info.sessionId, sequence: scr.seq + 1, width: m.width, height: m.height, monitorId: m.id, codec: scr.forceKey ? 1 : 2 }));
  }
  function screenFor(id, monitorId) {
    const info0 = getSession(id); if (!info0 || !info0.monitors.length) return null;
    const mid = Number.isInteger(monitorId) && info0.monitors.some((m) => m.id === monitorId) ? monitorId : (lastInput.has(id) ? lastInput.get(id) : info0.activeMonitorId);
    const k = id + ':' + mid;
    let s = screens.get(k);
    if (!s) { s = new MockScreen(info0); s.setMonitor(mid); screens.set(k, s); }
    return s;
  }
  const screensOf = (id) => Array.from(screens.entries()).filter(([k]) => k.startsWith(id + ':')).map(([, v]) => v);
  /* A removed monitor takes its picture along. The next one may get the same number. */
  function dropLostScreens(info) {
    const has = (mid) => info.monitors.some((m) => m.id === mid);
    for (const k of Array.from(screens.keys())) if (k.startsWith(info.sessionId + ':') && !has(Number(k.slice(info.sessionId.length + 1)))) screens.delete(k);
    if (!has(lastInput.get(info.sessionId))) lastInput.delete(info.sessionId);
  }
  function dropScreens(id) { for (const k of Array.from(screens.keys())) if (k.startsWith(id + ':')) screens.delete(k); lastInput.delete(id); }

  /* ---------- 커맨드 ---------- */
  // Like the app, which refuses what reads or weakens the sign-in while the settings are locked.
  function openGate(gate = state.host.settingsAccess?.gate) {
    if (gate?.state === 'authenticationRequired') throw '[td:settings.authRequired] Authenticate to access settings';
    if (gate?.state === 'blockedByRemote') throw '[td:settings.locked] Settings are locked during this session';
  }
  // Only factor flags are retained. A paused viewer uses a local proof, not the remote session's proof.
  let settingsProof = null;
  function syncWeakenGate(rules) {
    const sa = state.host.settingsAccess;
    let gate = sa.gate;
    if (hostSess?.state === 'connected' && hostSess.privacyPaused && sa.policy.remote !== 'allowAll') {
      const trusted = !hostSess.viewOnly && ['approval', 'pin', 'remembered'].includes(hostAuth)
        && (rules || deviceData().host.peerRules).some(rule => currentRule(rule, hostSess.peerId) && rule.policy === 'trusted');
      if (!trusted) {
        const local = settingsProof?.remote ? null : settingsProof;
        const pin = state.host.unattendedPinConfigured && !local?.pin;
        const totp = state.host.totpStatus.configured && !local?.totp;
        if (pin || totp) gate = { state: 'authenticationRequired', pin, totp, remoteSession: false };
      }
    }
    sa.weakenGate = gate.state === 'authenticationRequired' ? gate : undefined;
    return gate;
  }
  const selections = new Map();
  function dropUnlock(sa) {
    const { local } = sa.policy;
    settingsProof = null;
    sa.leaseActive = undefined;
    sa.gate = local === 'off' ? { state: 'allowed' } : {
      state: 'authenticationRequired',
      pin: local === 'pinOnly' || local === 'pinAndTotp',
      totp: local === 'totpOnly' || local === 'pinAndTotp',
      remoteSession: false,
    };
  }
  const handlers = {
    async window_move({ sessionId, operation }) {
      const { sourceId, destinationId, token, kind } = operation;
      const info = getSession(sessionId), owner = myLabel(sessionId);
      if (!owner || info?.state !== 'connected' || info.viewOnly || info.activeDesktop !== 'default' ||
          info.displayState !== 'ready' || info.uipiBlocked || !info.capabilities.includes('moveWindow')) return { code: 'forbidden' };
      const foreground = info.capabilities.includes('moveForegroundWindow');
      if ((kind === 'inspect' || (!foreground && kind === 'move')) && !winsOf(sessionId)[owner]?.includes(sourceId)) return { code: 'wrongMonitor' };
      const key = crypto.randomUUID().replaceAll('-', '');
      const valid = id => info.monitors.some(m => m.id === id);
      if (!valid(sourceId)) return { code: 'unavailable' };
      if (kind === 'inspect') {
        const active = P.has('foreground') ? Number(P.get('foreground')) : sourceId;
        if (!valid(active)) return { code: 'noWindow' };
        if (!foreground && active !== sourceId) return { code: 'wrongMonitor' };
        selections.set(key, { sessionId, sourceId: active, anchorId: sourceId, owner, epoch: info.epoch, at: Date.now() });
        return { code: 'ready', token: key, title: 'TailnetDesk · Notes', ...(foreground && { sourceId: active }) };
      }
      const selection = selections.get(token);
      if (!selection || selection.sessionId !== sessionId || selection.owner !== owner || selection.sourceId !== sourceId ||
          selection.epoch !== info.epoch || Date.now() - selection.at >= 30000) return { code: 'changed' };
      if (kind === 'move' && !winsOf(sessionId)[owner]?.includes(selection.anchorId)) return { code: 'changed' };
      selections.delete(token);
      if (kind === 'move' && !selection.moved && valid(destinationId) && destinationId !== sourceId) {
        selections.set(key, { ...selection, moved: true, at: Date.now() });
        TD.mock.windowMoves.push({ sourceId, destinationId });
        return { code: 'moved', token: key };
      }
      if (kind === 'undo' && selection.moved) {
        TD.mock.windowMoves.push({ undo: sourceId });
        return { code: 'undone' };
      }
      return { code: 'unavailable' };
    },
    async get_quick_actions({ peerId }) {
      const json = readActions(peerId);
      snapshots.set(peerId, json);
      return TD.parseJSON(json);
    },
    async save_quick_actions({ peerId, config, expected }) {
      const current = TD.quick.normalize(checkedActions(peerId));
      if (JSON.stringify(current) !== JSON.stringify(expected)) throw 'Quick actions changed';
      if (/(^|\+)(Ctrl|Alt|Shift|Win)$/.test(config.viewerShortcuts?.disconnect || '')) throw 'Invalid local shortcut';
      const saved = TD.quick.normalize(config);
      const book = actionStore();
      book.shortcuts = clientKeys(saved);
      book.peers = { ...book.peers, [peerId]: peerActions(saved) };
      localStorage.setItem(ACTION_STORE, JSON.stringify(book));
      snapshots.set(peerId, readActions(peerId));
      emit('tailnet://quick-actions-changed', { shared: true });
      return saved;
    },
    async run_quick_action({ sessionId, actionId }) {
      const info = getSession(sessionId);
      if (!info || info.state !== 'connected' || info.viewOnly || info.activeDesktop !== 'default'
        || info.displayState !== 'ready' || info.uipiBlocked || !info.capabilities.includes('quickActionChord')) throw 'Remote control unavailable';
      const action = checkedActions(info.peerId).actions.find(a => a.id === actionId);
      if (!action) throw 'Unknown quick action';
      TD.mock.runs.push({ sessionId, actionId, keysDisplay: action.keysDisplay });
      return true;
    },
    async get_app_state() {
      // ?qadelay=ms : 첫 상태 응답만 늦춰 정적 스켈레톤 · 0ms 첫 페인트를 확인 (QA 전용)
      if (QA_DELAY && !state.qaDelayed) { state.qaDelayed = true; await sleep(QA_DELAY); }
      const s = readSessions(); const live = Object.values(s).filter(isLive).map((x) => project(x));
      // 실제 백엔드(state.rs)와 동일: activeSession 은 발신이 없으면 수신(호스트) 세션으로 폴백
      const deviceAccess = deviceData();
      const tailnet = shownTailnet(deviceAccess.host);
      if (deviceAccess.remembered.length && tailnet.peers !== state.tailnet.peers) {
        const visible = new Set(tailnet.peers.map(p => p.peerId));
        deviceAccess.remembered = deviceAccess.remembered.filter(item => visible.has(item.peerId));
      }
      deviceAccess.host = supportsRemember && !tailnet.peerTagPolicyUnavailable ? accessDto(deviceAccess.host) : null;
      return { appVersion: '1.4.4', deviceAccess, tailnet, host: hostDto(), service: state.service, virtualDisplay: JSON.parse(JSON.stringify(state.virtualDisplay)), hardwareEncoder: state.hardwareEncoder, activeSession: live[0] || hostSess, hostSession: hostSess, viewerSessions: live, pendingApprovals: state.approvals.slice(), uiPreferences: state.prefs };
    },
    async refresh_peers() {
      await sleep(250);
      if (scenario === 'error' && !state.recovered) throw 'tailscale cli not installed or unreachable: status exit 1';
      state.tailnet.peers.forEach((p) => { if (p.online && p.latencyMs != null && p.latencyMs < 900) p.latencyMs = Math.max(1, Math.round(p.latencyMs * (0.85 + Math.random() * 0.3))); });
      return shownTailnet(deviceData().host);
    },
    async ping_peer({ peerIp }) {
      const p = state.tailnet.peers.find((x) => x.tailscaleIp === peerIp) || basePeers().find((x) => x.tailscaleIp === peerIp);
      if (!p || !p.online) return { peerIp, connectionKind: 'offline', latencyMs: null };
      return { peerIp, connectionKind: p.connectionKind, latencyMs: Math.max(1, Math.round(p.latencyMs * (0.85 + Math.random() * 0.3))) };
    },
    async set_host_enabled({ enabled, state: shown }) { await sleep(Number(P.get('qabusy')) || 0); if (enabled) sameState(shown); state.host.enabled = !!enabled; state.host.firewallRuleActive = !!enabled; unreadRule = false; if (!enabled) { state.host.preLoginAccessEnabled = false; resetIncomingDevices(); } return toldHost(); },
    async set_host_firewall({ enabled }) {
      await sleep(Number(P.get('qabusy')) || 300);
      if (enabled && P.get('fwfail') === 'unauth') throw '[td:firewall.unauthorized] Firewall update not authorized or failed';
      if (enabled && P.get('fwfail') === 'legacy') throw 'Firewall update not authorized or failed';
      if (enabled && P.get('fwfail') === 'offline') throw '[td:firewall.tailscaleOffline] Tailscale is offline';
      if (!enabled && P.get('fwfail') === 'changed') throw '[td:firewall.ownRuleChanged] The rule is not the one that was added';
      if (!state.host.enabled && enabled) throw '[td:firewall.failed] remote access is off';
      unreadRule = !enabled && P.get('fwfail') === 'stays';
      state.host.firewallRuleActive = !!enabled; return toldHost();
    },
    async set_unattended_pin({ enabled, pin }) {
      if (enabled) { const e = pinError(pin); if (e) throw e; }
      state.host.unattendedPinConfigured = !!enabled;
      if (!enabled) state.host.preLoginAccessEnabled = false;
      resetIncomingDevices(); return hostDto();
    },
    async set_remember_policy({ enabled }) {
      await sleep(Number(P.get('qabusy')) || 0);
      if (P.get('rememberError') === '1') throw '[td:auth.rememberUnavailable]';
      const data = deviceData();
      data.host.enabled = !!enabled;
      if (!enabled) data.host.devices = [];
      saveDevices(data);
      return accessDto(data.host);
    },
    async revoke_remembered_device({ id }) {
      const data = deviceData();
      data.host.devices = data.host.devices.filter(item => item.id !== id);
      saveDevices(data);
      return accessDto(data.host);
    },
    async get_device_access({ sessionId }) {
      return offers.get(sessionId)?.expiresAtUnix || null;
    },
    async remember_device({ sessionId, remember }) {
      const offer = offers.get(sessionId);
      const info = getSession(sessionId);
      if (remember && offer?.authenticatedAt && info?.state === 'connected') {
        if (offer.armed) return null;
        offer.armed = true;
        onRememberSession(info);
        return 'pendingUnlock';
      }
      offers.delete(sessionId);
      if (!remember || !offer) return null;
      if (info?.state !== 'connected' || info.activeDesktop !== 'default' || info.displayState === 'desktopHeld'
        || info.uipiBlocked || info.viewOnly !== offer.viewOnly || P.get('rememberError') === '1') throw '[td:auth.rememberUnavailable]';
      return saveRemembered(info, offer.expiresAtUnix);
    },
    async forget_device({ id }) {
      const data = deviceData();
      const saved = data.remembered.find(item => item.id === id);
      if (saved) {
        for (const sid of offers.keys()) {
          if (getSession(sid)?.peerId === saved.peerId) offers.delete(sid);
        }
      }
      data.remembered = data.remembered.filter(item => item.id !== id);
      saveDevices(data);
      return true;
    },
    async respond_approval({ requestId, allow, remember }) {
      // 누락 · 중복 · 만료 · 취소 → Ok(false) (diag-timeout-astra-3 §승인)
      const req = state.approvals.find((r) => r.requestId === requestId);
      const had = !!req;
      const data = deviceData();
      const permit = !!(allow && req?.canRemember && remember && data.host.enabled);
      TD.mock.lastApproval = { requestId, allow: !!allow, remember: permit };
      if (permit && P.get('rememberAccepted') === '1') {
        data.host.devices = data.host.devices.filter(item => item.peerIp !== req.peerIp);
        data.host.devices.push({
          id: req.requestId, peerName: req.peerName, peerIp: req.peerIp,
          viewOnly: req.viewOnly, expiresAtUnix: nowSeconds() + 86400,
        });
        saveDevices(data);
      }
      state.approvals = state.approvals.filter((r) => r.requestId !== requestId);
      return had;
    },
    /* ---------- v0.4 (§11.2) ---------- */
    async cancel_connect({ peerId }) {
      const c = connecting.get(peerId);
      if (!c) return false;
      c.cancelled = true; connecting.delete(peerId);
      TD.mock.cancels.push(peerId);
      return true;
    },
    async get_pending_approvals() {
      const now = Date.now() / 1000;
      state.approvals = state.approvals.filter((r) => now - r.requestedAtUnix < 30);
      TD.mock.pendingQueries += 1;
      return state.approvals.slice();
    },
    async connect_peer({ request }) {
      TD.mock.lastRequest = Object.assign({}, request, {
        pin: request.pin ? '***' : null,
        otpCode: request.otpCode ? '***' : null,
        oneTimeCode: request.oneTimeCode ? '***' : null,
      });
      const p = state.tailnet.peers.find((x) => x.peerId === request.peerId);
      if (!p) throw 'peer not verified in current tailnet: ' + request.peerId;
      requirePeerTags(p);
      if (state.prefs.lockedPeerIds.includes(p.peerId)) throw '[td:peer.outboundLocked] Outbound connection locked';
      // Like the app: a PC that is connected, reconnecting or being connected is refused before anything is asked.
      if (connecting.has(p.peerId) || Object.values(readSessions()).some((x) => isLive(x) && x.peerId === p.peerId)) throw 'Viewer unavailable or already connected';
      const locked = p.screenLocked || P.get('pinRequired') === '1';
      // ?qaconnect=ms : 연결 대기(승인 대기 · PIN 확인) 단계를 길게 유지해 행 대기 UI 를 확인 (QA 전용)
      // §11.2 tailnet://connect-stage — 실제 단계만 표시(가짜 450ms 타이머 없음) · cancel_connect 로 즉시 중단
      const c = { cancelled: false };
      connecting.set(p.peerId, c);
      const stage = (st, extra) => { if (!c.cancelled && P.get('nostage') !== '1') emit('tailnet://connect-stage', Object.assign({ peerId: p.peerId, stage: st }, extra || {})); };
      const wait = async (ms) => { const end = Date.now() + ms; while (Date.now() < end) { if (c.cancelled) throw '[td:connect.cancelled] Connection cancelled'; await sleep(Math.min(40, end - Date.now())); } if (c.cancelled) throw '[td:connect.cancelled] Connection cancelled'; };
      let effectiveViewOnly = !!request.viewOnly;
      try {
        stage('dialing'); await wait(120);
        if (P.get('fpfail') === '1') throw 'Fingerprint discovery failed: tls identity error: deadline has elapsed';
        stage('fingerprint'); await wait(120);
        stage('handshaking'); await wait(120);
        if (P.get('totpUnsupported') === '1' && (request.mode === 'totpOnly' || request.mode === 'oneTimeCode' || request.otpCode)) {
          throw '[td:totp_unsupported] Host does not support OTP or one-time codes';
        }
        const peerPolicy = (TD.mock.peerAuthPolicy && TD.mock.peerAuthPolicy[p.peerId]) || P.get('authPolicy') || null;
        if (request.mode === 'oneTimeCode') {
          if (P.get('otcUnavailable') === '1') throw '[td:otc_unavailable] One-time code unavailable';
          const clean = String(request.oneTimeCode || '').replace(/[\s-]+/g, '').toUpperCase();
          if (!/^[A-Z0-9]{8}$/.test(clean) || clean === '00000000') throw '[td:otc_unavailable] One-time code invalid or expired';
          const active = pruneOtc();
          const idx = active.findIndex((item) => item.code.replace(/[\s-]+/g, '').toUpperCase() === clean);
          if (idx < 0) {
            pushSecurityLog({ bucket: 'alert', event: 'authFailed', peerId: p.peerId, peerName: p.hostName, peerIp: p.tailscaleIp, detail: 'oneTimeCode' });
            throw '[td:otc_unavailable] One-time code invalid or expired';
          }
          const matched = active[idx];
          if (matched.viewOnly) effectiveViewOnly = true;
          otcList.splice(idx, 1);
          emit('tailnet://host-state-changed', JSON.parse(JSON.stringify(hostDto())));
        } else {
          if (locked && effectiveViewOnly) throw 'Interactive desktop unavailable';
          if (peerPolicy === 'pinOnly' && request.mode === 'totpOnly') throw '[td:totp_unsupported] Host does not support OTP alone';
          if (peerPolicy === 'totpOnly' && request.mode === 'unattendedPin') {
            throw '[td:totp_only_required] TOTP authentication required';
          }
          if (peerPolicy === 'pinAndTotp' && request.mode === 'unattendedPin' && !request.otpCode) {
            throw '[td:otp_required] Second-factor OTP code required';
          }
          // Like the app: a locked PC that takes an OTP alone has no PIN to ask for.
          if (locked && peerPolicy === 'totpOnly' && request.mode === 'hostApprovalPopup') throw '[td:auth.modeUnavailable] Host does not allow this sign-in method';
          if (locked && peerPolicy === 'totpOnly' && request.mode === 'rememberedDevice') throw '[td:auth.rememberExpired] Device access unavailable';
          if (locked && request.mode !== 'unattendedPin' && request.mode !== 'totpOnly') throw '[td:auth.pinRequired] PIN required';
          // The mock keeps one policy store for both ends: an always-approve PC refuses the PIN and asks its user instead.
          if (request.mode === 'unattendedPin' && effectiveInbound(deviceData().host, p.peerId) === 'alwaysApprove') {
            if (locked) throw '[td:auth.pinUnavailable] PIN unavailable';
            request = Object.assign({}, request, { mode: 'hostApprovalPopup', pin: null });
            stage('approvalRequired', { timeoutSecs: 30 });
          }
        }
        if (request.mode === 'hostApprovalPopup') stage('approvalSent', { timeoutSecs: 30 });
        else stage(request.mode === 'rememberedDevice' ? 'rememberVerifying' : 'pinVerifying');
        await wait(QA_CONNECT || (request.mode === 'hostApprovalPopup' ? 1240 : 440));
      } finally { if (connecting.get(p.peerId) === c) connecting.delete(p.peerId); }
      requirePeerTags(p);
      if (!p.online) throw 'peer not verified in current tailnet: offline';
      if (request.mode === 'unattendedPin' && (!request.pin || request.pin === '000000')) {
        pushSecurityLog({ bucket: 'alert', event: 'authFailed', peerId: p.peerId, peerName: p.hostName, peerIp: p.tailscaleIp, detail: 'pin' });
        throw 'unauthorized: PIN이 올바르지 않습니다';
      }
      if ((request.mode === 'totpOnly' || request.otpCode) && (!/^\d{6}$/.test(String(request.otpCode || '').replace(/\s+/g, '')) || String(request.otpCode || '').replace(/\s+/g, '') === '000000')) {
        pushSecurityLog({ bucket: 'alert', event: 'authFailed', peerId: p.peerId, peerName: p.hostName, peerIp: p.tailscaleIp, detail: 'totp' });
        throw '[td:totp.invalidCode] OTP code does not match';
      }
      const live = Object.values(readSessions()).filter(isLive);
      if (live.length >= MAX_VIEWER_SESSIONS) throw 'busy: 동시에 연결할 수 있는 PC는 최대 4대입니다';
      if (P.get('tofu') === '1' && p.peerId === 'nT7kQ2CNTRL' && !(TD.parseJSON(localStorage.getItem(TKEY) || '{}'))[p.peerId]) {
        emit('tailnet://tofu-mismatch', { peerId: p.peerId, peerName: p.hostName, peerIp: p.tailscaleIp, expectedFingerprint: '4C:9E:21:B7:0D:5A:E3:11:6F:A0:28:D4:91:0C:7B:E2:44:5A:D8:16:2B:90:4E:11:C7:AF:63:D0:C4:5D:E8:20', actualFingerprint: 'A1:07:5F:C2:9B:33:E8:40:12:DD:7A:6C:F0:58:21:9E:B4:0A:73:C9:5E:16:8F:E2:3D:A7:41:BC:09:6E:F2:D5' });
        throw '[td:tofu.mismatch] Host fingerprint changed';
      }
      const saved = deviceData().remembered.find(item => item.peerId === p.peerId);
      const reuse = request.mode === 'rememberedDevice';
      if (reuse && (!allowRemoteRemember || !saved || (saved.viewOnly && !effectiveViewOnly) || P.get('rememberRevoked') === '1')) {
        throw '[td:auth.rememberExpired]';
      }
      stage('opening');
      const hevc = P.get('hevc') === '1' || (!!request.hevcSupported && !!request.h264Supported && P.get('hevc') !== '0');
      const quality = Object.hasOwn(request, 'quality') ? request.quality : undefined;
      const info = makeSession('sess-' + Math.random().toString(36).slice(2, 10), p, effectiveViewOnly, hevc, quality);
      if (locked) info.activeDesktop = 'winlogon';
      if (reuse) info.rememberViewOnly = saved.viewOnly;
      else if (request.mode === 'hostApprovalPopup' && effectiveViewOnly) info.rememberViewOnly = true;
      if (request.mode !== 'oneTimeCode') {
        if (locked && supportsRemember && (request.mode === 'unattendedPin' || request.mode === 'totpOnly') && info.capabilities.includes('desktopState')) {
          offers.set(info.sessionId, { viewOnly: info.viewOnly, authenticatedAt: nowSeconds() });
        } else if (!reuse && allowRemoteRemember && !locked) {
          offers.set(info.sessionId, { viewOnly: info.viewOnly, expiresAtUnix: nowSeconds() + 86400 });
        }
      }
      pushSecurityLog({ bucket: 'access', event: 'sessionAccepted', peerId: p.peerId, peerName: p.hostName, peerIp: p.tailscaleIp, detail: info.viewOnly ? 'viewOnly' : 'control' });
      saveSession(info);
      emit('tailnet://session-state', info);
      return project(info);
    },
    async disconnect_session({ sessionId }) {
      offers.delete(sessionId);
      dropPending(sessionId); // 종료 시 호스트가 원본 해상도 · 가리기를 모두 되돌림
      const info = updateSession(sessionId, { state: 'disconnected', reconnectAttempt: 0, reconnectMax: 0 });
      endTransfers(sessionId);
      dropScreens(sessionId);
      saveReg(sessionId, { seq: regOf(readWins(), sessionId).seq, wins: {} });
      return !!info;
    },
    async send_session_control({ sessionId, command }) {
      const info = getSession(sessionId); if (!info || info.state !== 'connected') throw 'session not found';
      switch (command.kind) {
        case 'selectMonitor': {
          if (!info.monitors.some((m) => m.id === command.monitorId)) throw 'Unknown monitor';
          // 레거시: 호출한 창의 집합을 그 모니터 1개로 교체 (v0.3 뷰어는 set_window_monitors 사용)
          await handlers.set_window_monitors({ sessionId, monitorIds: [command.monitorId] });
          break;
        }
        case 'setQuality': updateSession(sessionId, { quality: command.profile, targetFps: command.targetFps }); break;
        case 'setViewOnly':
          if (!command.viewOnly && info.rememberViewOnly) throw '[td:auth.rememberViewOnly]';
          // 보기 전용으로 바뀌면 호스트가 화면 가리기를 스스로 해제 (계약 §3 Feature 2 해제 트리거 5)
          if (command.viewOnly && info.hostCurtainActive) emitCurtain(updateSession(sessionId, { hostCurtainActive: false }), 'viewOnly');
          updateSession(sessionId, { viewOnly: command.viewOnly }); screensOf(sessionId).forEach((x) => { x.info.viewOnly = command.viewOnly; x.forceKey = true; }); break;
        case 'requestKeyframe': TD.mock.keyRequests++; screensOf(sessionId).forEach((x) => { x.forceKey = true; notifyFrame(x); }); break;
        case 'setVideoCodec': return handlers.set_video_codec({ sessionId, preference: command.preference });
        case 'sendSas': { TD.mock.sasRequests++; const x = screenFor(sessionId); if (x) x.sas(); screensOf(sessionId).forEach((y) => { if (x && y !== x) { y.desktop = x.desktop; y.forceKey = true; notifyFrame(y); } }); break; }
        case 'disconnect': await handlers.disconnect_session({ sessionId }); break;
        default: throw 'unknown control';
      }
      return true;
    },
    async set_video_codec({ sessionId, preference }) {
      const info = getSession(sessionId); if (!info || info.state !== 'connected') throw 'Session unavailable';
      if (!info.capabilities.includes('videoHevc')) throw 'Host does not advertise videoHevc';
      if (!['auto', 'hevc', 'h264'].includes(preference)) throw 'Invalid codec preference';
      TD.mock.codecCalls.push({ kind: 'setVideoCodec', sessionId, preference });
      updateSession(sessionId, { videoCodecPreference: preference, hevcLocked: info.hevcLocked && preference === 'h264' });
      return true;
    },
    async report_video_codec_fallback({ sessionId, monitorId, failedCodec, reason, lastGoodSeq }) {
      const info = getSession(sessionId); if (!info || info.state !== 'connected') throw 'Session unavailable';
      if (!info.capabilities.includes('videoHevc')) throw 'Host does not advertise videoHevc';
      if (!['hevcAnnexB', 'h264AnnexB'].includes(failedCodec)) throw 'Invalid codec feedback';
      if (!['unsupported', 'decodeError', 'hardwareUnavailable', 'resourceExhausted', 'timeout'].includes(reason)) throw 'Invalid codec feedback';
      if (!info.monitors.some((m) => m.id === monitorId)) throw 'Unknown monitor';
      TD.mock.codecCalls.push({ kind: 'reportVideoCodecFallback', sessionId, monitorId, failedCodec, reason, lastGoodSeq: lastGoodSeq || 0 });
      if (failedCodec === 'hevcAnnexB') updateSession(sessionId, { hevcLocked: true });
      return true;
    },
    async send_session_input({ sessionId, event }) {
      const info = getSession(sessionId); if (!info || info.state !== 'connected') throw 'Session ended';
      // 계약 §3 Feature 3: 가림 중에는 ReleaseAllKeys 만 통과
      if (info.privacyPaused && event.kind !== 'releaseAllKeys') throw '[td:privacy.paused] Host paused screen sharing';
      if (event.kind === 'mouseMove') {
        // §10.5: MouseMove.monitorId 는 호출 창의 window_monitors 소속이어야 함
        const me = myLabel(sessionId); const mine = me ? winsOf(sessionId)[me] : null;
        if (mine && !mine.includes(event.monitorId)) throw 'Wrong monitor';
        lastInput.set(sessionId, event.monitorId);
      }
      const scr = screenFor(sessionId, event.kind === 'mouseMove' ? event.monitorId : undefined); if (!scr) throw 'session not found';
      if (scr.info.viewOnly && event.kind !== 'releaseAllKeys') throw 'view only';
      scr.input(event);
      notifyFrame(scr);
      return true;
    },
    async get_service_status() { return state.service; },
    async get_virtual_display_status() { return JSON.parse(JSON.stringify(state.virtualDisplay)); },
    /* ---------- v0.4 (§11.3) VDD ---------- */
    async install_virtual_display() {
      await sleep(Number(P.get('qabusy')) || 700);
      if (P.get('vddinstall') === 'fail') throw '[td:vdd.installFailed] Installer signature verification failed';
      if (P.get('vddinstall') === 'timeout') throw '[td:vdd.installTimeout] Installer is still running';
      const v = state.virtualDisplay;
      Object.assign(v, P.get('vddinstall') === 'restart' ? { driverState: 'restartRequired', detected: true, canAdd: false } : { driverState: 'ready', detected: true, canAdd: true }, { driverName: 'MttVDD (Virtual Display Driver)' });
      return v;
    },
    async add_virtual_monitor({ sessionId, width, height, refreshHz }) {
      if (TD.mock.vddResult === false) return false;
      if (TD.mock.vddResult) throw TD.mock.vddResult;
      if (!(width >= 640 && width <= 7680 && height >= 480 && height <= 4320 && refreshHz >= 24 && refreshHz <= 240)) throw '[td:vdd.invalid] Invalid display mode';
      await sleep(Number(P.get('qabusy')) || 400);
      if (!sessionId) {
        const v = state.virtualDisplay;
        if (v.managedMonitorIds.length >= 4) throw '[td:vdd.limit] Too many virtual displays';
        if (v.driverState !== 'ready' || !v.canAdd) throw '[td:vdd.notInstalled] Virtual display driver is not ready';
        const id = Math.max(9, ...v.managedMonitorIds) + 1;
        v.managedMonitorIds = v.managedMonitorIds.concat([id]); countVdd(v);
        TD.mock.vddAdds.push({ local: true, width, height, refreshHz });
        return true;
      }
      const info = getSession(sessionId); if (!info || info.state !== 'connected') throw 'Session ended';
      if (!info.canAddVirtualDisplay) throw '[td:vdd.denied] Remote virtual display control is not allowed on the remote PC';
      if (info.displayState === 'desktopHeld') throw '[td:vdd.busy] Remote PC is on a secure screen';
      const id = info.monitors.reduce((a, m) => Math.max(a, m.id), 0) + 1;
      const x = info.monitors.reduce((a, m) => Math.max(a, m.originX + m.width), 0);
      const mon = { id, name: '가상 모니터 (VDD)', width, height, originX: x, originY: 0, dpiScalePercent: 100, isPrimary: !info.monitors.length, isVirtual: true };
      const monitors = info.monitors.concat([mon]);
      // 대기 창(모니터 0개)은 새 화면을 자동으로 받음 (design-astra-3 §4.2.5)
      const r = regOf(readWins(), sessionId);
      for (const w of Object.keys(r.wins)) if (!r.wins[w].length) { r.wins[w] = [id]; break; }
      writeWins(Object.assign(readWins(), { [sessionId]: r }));
      TD.mock.vddAdds.push({ sessionId, width, height, refreshHz });
      const next = updateSession(sessionId, { monitors, activeMonitorId: info.activeMonitorId == null ? id : info.activeMonitorId, displayState: 'ready', managedVirtualIds: (info.managedVirtualIds || []).concat([id]), epoch: (info.epoch || 1) + 1 });
      emit('tailnet://desktop-state', { sessionId, desktop: next.activeDesktop || 'default', displayState: 'ready', controllable: !next.viewOnly, uipiBlocked: !!next.uipiBlocked, epoch: next.epoch });
      saveReg(sessionId, r);
      return true;
    },
    async remove_virtual_monitor({ sessionId, monitorId }) {
      if (TD.mock.vddResult === false) return false;
      if (TD.mock.vddResult) throw TD.mock.vddResult;
      await sleep(Number(P.get('qabusy')) || 300);
      if (!sessionId) {
        const v = state.virtualDisplay;
        if (!v.managedMonitorIds.includes(monitorId)) throw '[td:vdd.notManaged] Not a managed virtual display';
        v.managedMonitorIds = v.managedMonitorIds.filter((x) => x !== monitorId); countVdd(v);
        return true;
      }
      const info = getSession(sessionId); if (!info || info.state !== 'connected') throw 'Session ended';
      if (!info.canRemoveVirtualDisplay || !(info.managedVirtualIds || []).includes(monitorId)) throw '[td:vdd.denied] Not a managed virtual display';
      const monitors = info.monitors.filter((m) => m.id !== monitorId);
      if (!monitors.length || info.monitors.find((m) => m.id === monitorId)?.isPrimary) throw '[td:vdd.primaryMonitor] Cannot remove the primary monitor';
      const pending = pendingModes.get(sessionId);
      if (pending?.monitorId === monitorId) { clearTimeout(pending.timer); pendingModes.delete(sessionId); }
      const modeState = Object.assign({}, info.modeState);
      delete modeState[monitorId];
      const r = regOf(readWins(), sessionId);
      for (const w of Object.keys(r.wins)) r.wins[w] = r.wins[w].filter((m) => m !== monitorId);
      const closed = settleWindows(r, monitors);
      writeWins(Object.assign(readWins(), { [sessionId]: r }));
      const me = P.get('sessionId') === sessionId ? TD.mock._label || P.get('win') : null;
      const next = updateSession(sessionId, { monitors, modeState, activeMonitorId: monitors[0].id, displayState: 'ready', managedVirtualIds: info.managedVirtualIds.filter((x) => x !== monitorId), epoch: (info.epoch || 1) + 1 });
      dropLostScreens(next);
      emit('tailnet://desktop-state', { sessionId, desktop: next.activeDesktop || 'default', displayState: 'ready', controllable: !next.viewOnly, uipiBlocked: false, epoch: next.epoch });
      saveReg(sessionId, r);
      if (pending?.monitorId === monitorId) modeResult(next, { requestId: pending.requestId, monitorId, ok: false, code: 'unknownMonitor' }, null);
      for (const w of closed) if (w === me) setTimeout(() => window.close()); else closeNamed(winName(sessionId, w));
      return true;
    },
    async open_viewer_window({ sessionId, monitorId, monitorIds, replacement }) {
      const info = getSession(sessionId); if (!info) throw 'Session ended';
      const valid = (m) => Number.isInteger(m) && info.monitors.some((x) => x.id === m);
      const r = regOf(readWins(), sessionId);
      const pre = TD.mock.pendingWindow; TD.mock.pendingWindow = null;
      const focusOld = (w, o) => { if (pre && !pre.closed) pre.close(); const x = window.open('', winName(sessionId, w)); if (x) x.focus(); TD.mock.lastOpen = Object.assign({ sessionId, created: false, label: w }, o); return true; };
      let ids;
      if (Array.isArray(monitorIds) && monitorIds.length) {
        ids = Array.from(new Set(monitorIds));
        if (ids.length > 4 || !ids.every(valid)) throw 'Invalid or unsupported monitor selection';
        const same = Object.keys(r.wins).find((w) => JSON.stringify(r.wins[w]) === JSON.stringify(ids));
        if (same) return focusOld(same, { monitorIds: ids });
        if (ids.some(mid => ownerOf(r, mid))) throw 'Invalid or unsupported monitor selection';
      } else {
        if (!info.monitors.length) { const wl = Object.keys(r.wins)[0]; if (wl) return focusOld(wl, { monitorId: null }); ids = []; } // 0모니터 → 대기 창
        else {
          const mid = valid(monitorId) ? monitorId : (unionOf(r)[0] ?? info.monitors.find(m => m.isPrimary)?.id ?? info.monitors[0].id);
          const own = ownerOf(r, mid);
          if (own && own === myLabel(sessionId) && r.wins[own].length === 1 && valid(replacement) && !ownerOf(r, replacement)) {
            r.wins[own] = [replacement];
          } else if (own && own === myLabel(sessionId) && valid(monitorId) && r.wins[own].length > 1) {
            r.wins[own] = r.wins[own].filter(id => id !== mid);
          } else if (own) return focusOld(own, { monitorId: mid });
          ids = [mid];
        }
      }
      if (totalWindows() >= 6) { if (pre && !pre.closed) pre.close(); throw 'At most six viewer windows'; }
      if (unionOf(r).length + ids.length > 4) { if (pre && !pre.closed) pre.close(); throw 'Invalid or unsupported monitor selection'; }
      r.seq = (r.seq || 0) + 1;
      const label = 'w' + r.seq;
      r.wins[label] = ids;
      const pass = ['lang', 'nomon', 'remotevdd', 'monitors', 'windowMove'].filter((k) => P.get(k)).map((k) => '&' + k + '=' + encodeURIComponent(P.get(k))).join('');
      const url = 'viewer.html?mock=1&sessionId=' + encodeURIComponent(sessionId) + '&win=' + label + (ids.length ? '&monitorId=' + ids[0] : '') + '&peer=' + encodeURIComponent(info.peerId) + pass;
      const name = winName(sessionId, label);
      if (pre && !pre.closed) { pre.name = name; pre.location.href = url; pre.focus(); }
      else if (!window.open(url, name, 'width=1280,height=800')) throw 'Viewer window creation failed';
      saveReg(sessionId, r);
      TD.mock.lastOpen = { sessionId, monitorId: ids.length ? ids[0] : null, monitorIds: ids, label, created: true };
      return true;
    },
    async set_window_monitors({ sessionId, monitorIds, transfer, expected }) {
      const info = getSession(sessionId); if (!info || info.state !== 'connected') throw 'Session ended';
      const me = myLabel(sessionId); if (!me) throw 'Wrong viewer';
      const ids = Array.from(new Set(monitorIds || []));
      if (!ids.length || ids.length > 4 || !ids.every((m) => info.monitors.some((x) => x.id === m))) throw 'Invalid or unsupported monitor selection';
      const r = regOf(readWins(), sessionId);
      if (transfer) {
        const { source, replacement, anchor, kind } = transfer;
        const from = ownerOf(r, source), to = ownerOf(r, anchor);
        if (!from || ids.length !== r.wins[me].length || !ids.every(id => r.wins[me].includes(id))) throw 'Window set changed';
        if (kind === 'join' && to && from !== to && (from === me || to === me)) {
          r.wins[from] = r.wins[from].filter(id => id !== source);
          r.wins[to].push(source);
          const close = !r.wins[from].length;
          if (close) delete r.wins[from];
          saveReg(sessionId, r);
          if (close) {
            if (from === me) window.close();
            else closeNamed(winName(sessionId, from));
          }
          return unionOf(r);
        }
        if (!info.monitors.some(m => m.id === replacement) || ownerOf(r, replacement)) throw 'Window set changed';
        if (kind === 'separate' && from === me && ids.length === 1) {
          await handlers.open_viewer_window({ sessionId, monitorId: source, replacement });
          return openIds(sessionId);
        }
        if (kind === 'replace') {
          r.wins[from] = r.wins[from].map(id => id === source ? replacement : id);
          saveReg(sessionId, r);
          return unionOf(r);
        }
        throw 'Window set changed';
      }
      if (expected && (expected.length !== r.wins[me].length || !r.wins[me].every(id => expected.includes(id)))) throw 'Window set changed';
      const other = unionOf(r).filter(mid => !r.wins[me].includes(mid));
      if (ids.length !== monitorIds.length || ids.length + other.length > 4 || ids.some(mid => other.includes(mid))) {
        throw 'Invalid or unsupported monitor selection';
      }
      r.wins[me] = ids;
      saveReg(sessionId, r);
      ids.forEach((m) => { const x = screenFor(sessionId, m); if (x) { x.forceKey = true; notifyFrame(x); } });
      return ids.slice();
    },
    async close_viewer_window({ sessionId, monitorId }) {
      const r = regOf(readWins(), sessionId);
      const me = myLabel(sessionId);
      const w = Number.isInteger(monitorId) ? ownerOf(r, monitorId) : me || (Object.keys(r.wins).length === 1 ? Object.keys(r.wins)[0] : null);
      if (!w) return false;
      delete r.wins[w];
      saveReg(sessionId, r);
      // 마지막 창이 닫힐 때만 세션 종료
      if (!Object.keys(r.wins).length && isLive(getSession(sessionId))) await handlers.disconnect_session({ sessionId });
      if (w === me) window.close(); else closeNamed(winName(sessionId, w));
      return true;
    },
    async get_viewer_metrics({ sessionId, monitorId }) {
      const info = getSession(sessionId);
      const ids = regOf(readWins(), sessionId).wins[myLabel(sessionId)];
      if (!info || !ids) throw 'Wrong viewer';
      if (monitorId != null && !ids.includes(monitorId)) throw 'Wrong monitor';
      const peer = state.tailnet.peers.find(p => p.peerId === info.peerId);
      return {
        rttMs: info.state === 'connected' ? peer?.latencyMs ?? null : null,
        queueP50Us: null, queueP95Us: null, powerSaving: false,
        videoFpsTenths: null, videoBitsPerSecond: null,
        effectiveQuality: info.quality,
        effectiveFps: info.targetFps,
      };
    },
    async get_session_info({ sessionId, monitorId }) {
      const info = getSession(sessionId); if (!info) return null;
      // 직접 연 창(새로고침 등)도 레지스트리에 등록
      if (P.get('sessionId') === sessionId && info.state !== 'disconnected' && !myLabel(sessionId)) {
        const r = regOf(readWins(), sessionId);
        const want = P.get('win');
        const free = info.monitors.map((m) => m.id).filter((m) => !ownerOf(r, m));
        const mid = Number.isInteger(monitorId) && free.includes(monitorId) ? monitorId : free[0];
        const waiting = !info.monitors.length; // 0모니터: 빈 집합의 대기 창 한 개
        if ((mid != null || waiting) && totalWindows() < 6) {
          let label = want && !r.wins[want] ? want : null;
          if (!label) { r.seq = (r.seq || 0) + 1; label = 'w' + r.seq; }
          r.wins[label] = waiting ? [] : [mid];
          TD.mock._label = label;
          saveReg(sessionId, r);
        }
      }
      return project(info, monitorId);
    },
    async poll_viewer_frame({ sessionId, monitorId }) {
      if (TD.mock.waitFrame) return new ArrayBuffer(0);
      const info = getSession(sessionId); if (!info || info.state !== 'connected') return new ArrayBuffer(0);
      // 0모니터 대기 · 보안 화면 보류 중에는 프레임 0개 (§11.3)
      if (!info.monitors.length || (info.displayState && info.displayState !== 'ready')) return new ArrayBuffer(0);
      if (info.privacyPaused) return new ArrayBuffer(0); // 호스트가 가린 동안에는 픽셀 0바이트
      const me = myLabel(sessionId); const mine = me ? winsOf(sessionId)[me] : null;
      if (mine && mine.length > 1 && !Number.isInteger(monitorId)) throw 'Wrong monitor'; // 스플릿에서는 monitorId 필수
      if (mine && Number.isInteger(monitorId) && !mine.includes(monitorId)) throw 'Wrong monitor';
      const scr = screenFor(sessionId, Number.isInteger(monitorId) ? monitorId : mine ? mine[0] : undefined); if (!scr) return new ArrayBuffer(0);
      return scr.frame();
    },
    async set_session_monitors({ sessionId, monitorIds }) {
      const info = getSession(sessionId); if (!info) throw 'session not found';
      const ids = (monitorIds || []).filter((m) => info.monitors.some((x) => x.id === m)).slice(0, 4);
      const r = regOf(readWins(), sessionId);
      for (const w of Object.keys(r.wins)) { r.wins[w] = r.wins[w].filter((m) => ids.includes(m)); if (!r.wins[w].length) delete r.wins[w]; }
      saveReg(sessionId, r);
      return unionOf(r);
    },
    async send_file_to_peer({ sessionId, localPath }) {
      const info = getSession(sessionId); if (!info || info.state !== 'connected') throw 'session not found';
      if (info.viewOnly) throw 'unauthorized: view only';
      const fileName = String(localPath || '').split(/[\\/]/).pop() || 'file.bin';
      if (/[:*?"<>|]/.test(fileName)) throw 'invalid file name';
      return startFileSend(sessionId, fileName);
    },
    async prepare_copied_files({ sessionId }) {
      const owner = copiedOwner(sessionId);
      copiedGrant = null;
      if (P.get('clipfiles') === 'busy') throw '[td:clipboardFiles.busy] Try again shortly';
      if (P.get('clipfiles') === 'blocked') throw '[td:clipboardFiles.blocked] Copy files allowed for sharing';
      if (copiedError) throw copiedError;
      if (!copiedNames.length) throw '[td:clipboardFiles.empty] Copy local files first';
      if (P.get('clipfiles') === 'unsupported') throw '[td:clipboardFiles.unsupported] Copy local files only';
      const ticket = newRequestId();
      copiedGrant = { ...owner, ticket, expires: Date.now() + 10000 };
      return { ticket, files: copiedNames.map(name => ({ name, sizeBytes: mockFileSize(name) })) };
    },
    async send_copied_files({ sessionId, ticket }) {
      const grant = copiedGrant;
      if (!grant || grant.ticket !== ticket || grant.sessionId !== sessionId) throw copiedChanged;
      copiedGrant = null;
      const owner = copiedOwner(sessionId);
      if (Date.now() >= grant.expires || Object.keys(owner).some(key => owner[key] !== grant[key])) throw copiedChanged;
      let slots = 8;
      for (const t of transfers.values()) if (['queued', 'selecting', 'hashing', 'transferring'].includes(t.state)) slots--;
      if (copiedNames.length > slots) throw 'File transfer busy';
      return copiedNames.map(name => startFileSend(sessionId, name));
    },
    async discard_copied_files({ sessionId, ticket }) {
      if (copiedGrant && copiedGrant.sessionId === sessionId && copiedGrant.ticket === ticket
        && copiedGrant.label === myLabel(sessionId)) copiedGrant = null;
      return null;
    },
    async cancel_file_transfer({ transferId }) {
      const t = transfers.get(transferId); if (!t || !['selecting', 'hashing', 'transferring'].includes(t.state)) return false;
      clearTimeout(t.timer); t.state = 'cancelled'; t.bytesPerSec = 0;
      emitProgress(t);
      return true;
    },
    async open_downloads_folder() { TD.mock.downloadsOpened += 1; return true; },
    /* ---------- v0.4 (§11.4) 수신 폴더 · 파일 선택 · 전송 목록 · 별칭 · 자석 모드 ---------- */
    async pick_file_receive_dir() {
      await sleep(250);
      if (P.get('pickdir') === 'cancel') return null;
      state.dirCandidate = { dir: 'D:\\받은 파일\\TailnetDesk 수신', at: Date.now() };
      return state.dirCandidate.dir;
    },
    async set_file_receive_dir({ dir }) {
      await sleep(Number(P.get('qabusy')) || 200);
      if (dir != null) {
        // 60초 1회성 후보와 같아야 함 (임의 경로 저장 불가)
        const c = state.dirCandidate;
        if (!c || c.dir !== dir || Date.now() - c.at > 60000) throw '[td:fileReceiveDir.expired] Pick the folder again';
        state.dirCandidate = null;
        if (P.get('dirfail') === '1') throw '[td:fileReceiveDir.notWritable] Folder is not writable';
      }
      return savePrefs(Object.assign({}, state.prefs, { fileReceiveDir: dir == null ? null : dir }));
    },
    async pick_and_send_files({ sessionId }) {
      const info = getSession(sessionId); if (!info || info.state !== 'connected') throw 'Session ended';
      if (info.viewOnly) throw 'unauthorized: view only';
      TD.mock.picks += 1;
      await sleep(200);
      if (P.get('pickcancel') === '1') return [];
      const out = [];
      for (const name of ['2026 4분기 보고서.pdf', '현장 사진 모음.zip']) out.push(await handlers.send_file_to_peer({ sessionId, localPath: 'C:\\Users\\me\\Documents\\' + name }));
      return out;
    },
    async viewer_inbox({ sessionId }) {
      if (!myLabel(sessionId) || getSession(sessionId)?.state !== 'connected') throw 'Session ended';
      const files = Array.from(transfers.values()).reverse().filter(x => x.direction === 'receive' && x.state === 'done')
        .slice(0, 20).map(x => ({ name: x.savedName || x.fileName, sizeBytes: x.totalBytes }));
      return { files, custom: !!state.prefs.fileReceiveDir };
    },
    async open_viewer_inbox({ sessionId }) {
      if (!myLabel(sessionId) || getSession(sessionId)?.state !== 'connected') throw 'Session ended';
      TD.mock.downloadsOpened += 1;
      return true;
    },
    async request_host_file({ sessionId }) {
      const info = getSession(sessionId);
      if (!myLabel(sessionId) || info?.state !== 'connected') throw 'Session ended';
      if (!info.capabilities.includes('hostFilePicker')) throw 'Host file picker unavailable';
      if (info.viewOnly || info.displayState !== 'ready') throw 'File receive requires control';
      const t = { transferId: 'rx-' + (tSeq++), sessionId, isHost: false, direction: 'receive', fileName: '',
        bytesSent: 0, totalBytes: 0, bytesPerSec: 0, state: 'selecting', savedName: null, error: null };
      if (transfers.size >= 64) transfers.delete(transfers.keys().next().value);
      transfers.set(t.transferId, t);
      emitProgress(t);
      t.timer = setTimeout(() => {
        if (t.state !== 'selecting') return;
        t.fileName = '회의자료 12월.pdf';
        t.totalBytes = 1933317;
        t.state = 'transferring';
        emitProgress(t);
        t.timer = setTimeout(() => fileTick(t.transferId), 120);
      }, 300);
      return { ...t, timer: undefined };
    },
    async list_session_transfers({ sessionId }) {
      let completed = 0;
      return Array.from(transfers.values()).reverse().filter(x => x.sessionId === sessionId &&
        (!['done', 'failed', 'cancelled'].includes(x.state) || ++completed <= 20))
        .map(({ timer, fail, ...dto }) => dto);
    },
    async set_peer_alias({ peerId, alias }) {
      if (!state.tailnet.peers.some((p) => p.peerId === peerId)) throw 'peer not verified in current tailnet: ' + peerId;
      const map = Object.assign({}, state.prefs.peerAliases);
      if (alias == null) delete map[peerId];
      else { if (!aliasOk(alias)) throw '[td:alias.invalid] Alias must be 1-48 characters'; map[peerId] = alias.trim(); }
      if (Object.keys(map).length > 64) throw '[td:alias.limit] Too many aliases';
      return savePrefs(Object.assign({}, state.prefs, { peerAliases: map }));
    },
    /* v1.1.0 polish: 런처 목록에서 PC 숨기기 — 갱신된 UiPreferences 반환 (정규화는 normPrefs) */
    async set_peer_hidden({ peerId, hidden }) {
      if (P.has('sessionId')) throw 'Launcher required';
      openGate();
      if (P.get('preffail') === '1') throw '[td:prefs.failed] Settings could not be saved';
      const id = typeof peerId === 'string' ? peerId.trim() : '';
      const cur = state.prefs.hiddenPeerIds;
      TD.mock.hiddenCalls.push({ cmd: 'set_peer_hidden', peerId, hidden: !!hidden });
      return savePrefs(Object.assign({}, state.prefs, { hiddenPeerIds: !hidden ? cur.filter((x) => x !== id) : cur.includes(id) ? cur : cur.concat(id) }));
    },
    async set_hidden_peers({ peerIds }) {
      if (P.has('sessionId')) throw 'Launcher required';
      openGate();
      if (P.get('preffail') === '1') throw '[td:prefs.failed] Settings could not be saved';
      if (!Array.isArray(peerIds)) throw 'Invalid peer';
      TD.mock.hiddenCalls.push({ cmd: 'set_hidden_peers', peerIds: peerIds.slice() });
      return savePrefs(Object.assign({}, state.prefs, { hiddenPeerIds: peerIds }));
    },
    /* PC별 접근 제어 — 발신 연결 잠금: 갱신된 UiPreferences 반환 · 진행 중인 세션은 그대로 */
    async set_peer_locked({ peerId, locked }) {
      if (P.has('sessionId')) throw 'Launcher required';
      if (P.get('preffail') === '1') throw '[td:prefs.failed] Settings could not be saved';
      TD.mock.accessCalls.push({ cmd: 'set_peer_locked', peerId, locked });
      const rest = state.prefs.lockedPeerIds.filter((x) => x !== peerId);
      return savePrefs(Object.assign({}, state.prefs, { lockedPeerIds: locked ? rest.concat(peerId) : rest }));
    },
    /* 수신 정책: 갱신된 DeviceAccess 반환. 저장한 뒤 실제 적용되는 정책으로 세션 · 승인 요청 · 기억을 정리(enforceInbound) */
    async set_peer_inbound_policy({ peerId, policy }) {
      if (P.has('sessionId')) throw 'Launcher required';
      if (!INBOUND.includes(policy)) throw 'Invalid policy';
      if (!supportsRemember || P.get('rulefail') === '1') throw '[td:peer.policyUnavailable] Access rule could not be saved';
      const data = deviceData();
      const prev = data.host.peerRules.find((rule) => currentRule(rule, peerId));
      const p = state.tailnet.peers.find((x) => x.peerId === peerId);
      if (policy !== 'default' && !p) throw 'peer not verified in current tailnet: ' + peerId;
      TD.mock.accessCalls.push({ cmd: 'set_peer_inbound_policy', peerId, policy });
      const keepViewOnly = !!(prev && prev.viewOnlyOnly);
      data.host.peerRules = data.host.peerRules.filter((rule) => !currentRule(rule, peerId));
      if (policy !== 'default' || keepViewOnly) {
        data.host.peerRules.push({
          network: state.tailnet.tailnetName, peerId,
          peerName: p ? p.hostName : (prev?.peerName || peerId),
          peerIp: p ? p.tailscaleIp : (prev?.peerIp || ''),
          policy,
          viewOnlyOnly: keepViewOnly,
          updatedAtUnix: nowSeconds(),
        });
      }
      return enforceInbound(data);
    },
    async set_peer_tag_policy({ policy }) {
      const data = deviceData(), host = data.host;
      openGate(syncWeakenGate(host.peerRules));
      if (!supportsRemember || legacyTags || !host.peerTagPolicySupported || !tagPolicy(host) || P.get('rulefail') === '1') throw 'Peer tag policy unavailable';
      if (!TD.peerTags.valid(policy)) throw 'Invalid peer tag policy';
      const normalized = {
        network: policy.network,
        dnsSuffix: policy.dnsSuffix,
        tags: policy.tags.slice(),
        blockedTags: policy.blockedTags?.slice() || [],
        disabled: !!policy.disabled,
      };
      if (policy.inactiveTags?.length) normalized.inactiveTags = policy.inactiveTags.slice();
      const prior = host.peerTagPolicy;
      const needsNetwork = TD.peerTags.restricted(normalized)
        || (normalized.network && (normalized.network !== prior.network || normalized.dnsSuffix !== prior.dnsSuffix));
      if (needsNetwork && !sameTailnet(state.tailnet, normalized)) throw 'Tailnet changed';
      if (TD.peerTags.sameRules(prior, normalized)) return accessDto(host);
      if (hostSess && !hostSess.privacyPaused && tagPolicyLoosens(normalized, prior)) {
        throw '[td:settings.locked] Settings are locked during this session';
      }
      host.peerTagPolicy = normalized;
      saveDevices(data);
      TD.mock.accessCalls.push({ cmd: 'set_peer_tag_policy', policy: host.peerTagPolicy });
      pushSecurityLog({ event: 'peerTagPolicyChanged', detail: TD.peerTags.restricted(normalized) ? 'restricted' : 'disabled' });
      // The service invalidates remote leases only, including when the new rule ends a session.
      if (settingsProof?.remote) dropUnlock(state.host.settingsAccess);
      await enforceTags(host);
      toldHost();
      return accessDto(host);
    },
    /* 기본 수신 정책: 갱신된 DeviceAccess 반환 */
    async set_default_inbound_policy({ policy }) {
      if (P.has('sessionId')) throw 'Launcher required';
      if (!DEFAULT_INBOUND.includes(policy)) throw 'Invalid policy';
      if (!supportsRemember || P.get('rulefail') === '1') throw '[td:peer.policyUnavailable] Access rule could not be saved';
      TD.mock.accessCalls.push({ cmd: 'set_default_inbound_policy', policy });
      const data = deviceData();
      data.host.defaultInboundPolicy = policy;
      return enforceInbound(data);
    },
    async set_magnetic_snap({ enabled }) { savePrefs(Object.assign({}, state.prefs, { magneticSnap: !!enabled })); return windowPrefs(); },
    async set_toolbar_click_only({ enabled }) {
      if (P.get('preffail') === '1') throw '[td:prefs.failed] Settings could not be saved';
      savePrefs({ ...state.prefs, toolbarClickOnly: !!enabled });
      return windowPrefs();
    },
    async set_monitor_bar_collapsed({ enabled }) {
      if (P.get('preffail') === '1') throw '[td:prefs.failed] Settings could not be saved';
      savePrefs(state.prefs, { monitorBarCollapsed: !!enabled });
      return windowPrefs();
    },
    async set_auto_copy_sent_file_path({ enabled }) {
      if (P.get('preffail') === '1') throw '[td:prefs.failed] Settings could not be saved';
      savePrefs({ ...state.prefs, autoCopySentFilePath: !!enabled });
      return windowPrefs();
    },
    async set_auto_start({ enabled }) {
      await sleep(Number(P.get('qabusy')) || 0);
      if (P.get('autostart') === 'notInstalled') throw '[td:autostart.notInstalled]';
      if (enabled && P.get('autostart') === 'disabled') throw '[td:autostart.disabled] Enable TailnetDesk in Windows Startup apps';
      return savePrefs(Object.assign({}, state.prefs, { autoStartWithWindows: !!enabled }));
    },
    async set_allow_uac_control({ enabled, state: shown }) {
      await sleep(Number(P.get('qabusy')) || 0);
      if (!state.service || !state.service.runningAsSystem) throw '[td:service.unavailable] Service unavailable';
      if (P.get('uacfail') === 'admin') throw '[td:host.adminRequired] An administrator configured this host';
      const how = await confirmUacControl(shown);
      const next = !!enabled;
      state.host.allowUacControl = next;
      state.host.uacControlReady = next;
      writeStoredUac(next);
      savePrefs(Object.assign({}, state.prefs, { allowUacControl: next }));
      if (how === 'lost') throw '[td:prelogin.timeout] Elevated configuration timed out; verify current status';
      const dto = hostDto();
      emit('tailnet://host-state-changed', JSON.parse(JSON.stringify(dto)));
      return dto;
    },
    async trust_peer_fingerprint({ peerId, fingerprintSha256 }) {
      const hex = String(fingerprintSha256 || '').replace(/:/g, '');
      if (!/^[0-9A-Fa-f]{64}$/.test(hex)) throw 'invalid fingerprint';
      const t = TD.parseJSON(localStorage.getItem(TKEY) || '{}'); t[peerId] = hex.toUpperCase();
      localStorage.setItem(TKEY, JSON.stringify(t));
      return true;
    },
    async revoke_peer_fingerprint({ peerId }) { const t = TD.parseJSON(localStorage.getItem(TKEY) || '{}'); const had = !!t[peerId]; delete t[peerId]; localStorage.setItem(TKEY, JSON.stringify(t)); return had; },
    // Only direct reads include the current window's session override.
    async get_ui_preferences() { return windowPrefs(); },
    async update_ui_preferences({ prefs }) {
      await sleep(Number(P.get('qabusy')) || 0);
      if (prefs && prefs.language && !['system', 'ko', 'en', 'zh', 'ja'].includes(prefs.language)) throw 'Invalid language';
      if (P.get('preffail') === '1') throw '[td:prefs.failed] Settings could not be saved';
      // A viewer only saves its magnifier, like the app. The rest of its form is ignored.
      if (viewerId) {
        const { loupeShape, loupeSize, loupeZoom } = Object.assign({}, state.prefs, prefs || {});
        savePrefs(Object.assign({}, state.prefs, { loupeShape, loupeSize, loupeZoom }));
        return windowPrefs();
      }
      // 절대 경로(fileReceiveDir)는 set_file_receive_dir(60초 1회성 후보 검증)로만 바뀜 — 일반 저장은 무시
      return savePrefs(Object.assign({}, state.prefs, prefs || {}, {
        toolbarClickOnly: state.prefs.toolbarClickOnly, magneticSnap: state.prefs.magneticSnap, fileReceiveDir: state.prefs.fileReceiveDir, autoStartWithWindows: state.prefs.autoStartWithWindows, allowUacControl: state.prefs.allowUacControl, allowHostCurtain: state.prefs.allowHostCurtain, allowHevc: state.prefs.allowHevc,
        hiddenPeerIds: state.prefs.hiddenPeerIds, // 숨긴 PC 는 set_peer_hidden · set_hidden_peers 로만 바뀜
        lockedPeerIds: state.prefs.lockedPeerIds, // 연결 잠금은 set_peer_locked 로만 바뀜
        ...Object.fromEntries(HOST_OPTIONS.map((option) => [option, state.prefs[option]])), // set_host_option
      }));
    },
    /* ---------- v0.3 (§10) ---------- */
    async update_viewer_toolbar({ hiddenToolbarItems }) {
      if (!Array.isArray(hiddenToolbarItems) || hiddenToolbarItems.some((x) => !TOOLBAR_IDS.includes(x))) throw 'Invalid toolbar item';
      savePrefs(Object.assign({}, state.prefs, { hiddenToolbarItems, toolbarDefaultsV2: true }));
      return windowPrefs();
    },
    // The preview leaves the real clipboard alone.
    async copy_text({ text }) { if (!text) throw '[td:clipboard.empty] Nothing available to share'; },
    async clipboard_push({ sessionId }) {
      const info = getSession(sessionId); if (!info || info.state !== 'connected') throw 'Session ended';
      if (info.privacyPaused) throw '[td:privacy.paused] Host paused screen sharing';
      if (info.viewOnly) throw '[td:clipboard.viewOnly] view only';
      await sleep(180);
      const img = P.get('clipimg') === '1';
      emitTransfer(img ? { sessionId, direction: 'send', kind: 'image', bytes: 482113, width: 1440, height: 900 } : { sessionId, direction: 'send', kind: 'text', bytes: 46, preview: '테일넷 원격 연결 확인 · 12월 업무 보고' });
      return true;
    },
    async clipboard_pull({ sessionId }) {
      const info = getSession(sessionId); if (!info || info.state !== 'connected') throw 'Session ended';
      if (info.privacyPaused) throw '[td:privacy.paused] Host paused screen sharing';
      if (info.viewOnly) throw '[td:clipboard.viewOnly] view only';
      await sleep(220);
      emitTransfer({ sessionId, direction: 'receive', kind: 'image', bytes: 182344, width: 1280, height: 720 });
      return true;
    },
    // The preview has no clipboard of its own to send before a paste.
    async clipboard_sync_for_paste() { return false; },
    async set_clipboard_sync({ sessionId, enabled }) {
      const info = getSession(sessionId); if (!info || info.state !== 'connected') throw 'Session ended';
      info.clipboardAutoSync = !!enabled;
      saveSession(info);
      emitClipboardSync(sessionId, info.clipboardAutoSync);
      return true;
    },
    async acknowledge_service_receipt({ transferId }) {
      if (!transferId.startsWith('service-receipt:')) throw 'Not a service receipt';
      TD.mock.shownReceipts.add(transferId);
    },
    async open_transfer_folder({ transferId }) {
      if (!transfers.get(transferId)) throw '[td:transfer.notFound] Download no longer exists';
      TD.mock.folderOpened.push(transferId);
      return true;
    },
    async copy_remote_transfer_path({ sessionId, transferId }) {
      checkSentFile(sessionId, transferId, 'remoteFileHandoff', 'Remote file request requires host update');
      if (TD.mock.handOffDelay) await sleep(TD.mock.handOffDelay);
      if (TD.mock.handOffError) throw TD.mock.handOffError;
      TD.mock.remoteCopied.push(transferId);
      return true;
    },
    async drop_remote_transfer({ sessionId, transferId, monitorId, normX, normY }) {
      checkSentFile(sessionId, transferId, 'remoteFileHandoff', 'Remote file request requires host update');
      if (TD.mock.handOffDelay) await sleep(TD.mock.handOffDelay);
      if (TD.mock.handOffError) throw TD.mock.handOffError;
      TD.mock.remoteDrops.push({ transferId, monitorId, normX, normY });
      return true;
    },
    async drag_transfer_out({ transferId }) {
      const x = transfers.get(transferId);
      if (!x || x.direction !== 'receive' || x.state !== 'done') throw 'Unknown transfer';
      TD.mock.draggedOut.push(transferId);
      return true;
    },
    async reveal_remote_transfer({ sessionId, transferId }) {
      const check = () => checkSentFile(sessionId, transferId, 'remoteFileReveal', 'Remote folder reveal requires host update');
      check();
      if (TD.mock.revealDelay) { await sleep(TD.mock.revealDelay); check(); }
      if (TD.mock.revealError) throw TD.mock.revealError;
      TD.mock.remoteRevealed.push({ sessionId, transferId });
      return true;
    },
    async copy_transfer_path({ transferId }) {
      if (!transfers.get(transferId)) throw '[td:transfer.notFound] Download no longer exists';
      TD.mock.pathCopied.push(transferId);
      return true;
    },
    /* ---------- v1.1.0 (계약 §4.1): 수신 세션 끊기 · 클라이언트 화면 가리기 · 호스트 화면 가리기 허용 ---------- */
    async disconnect_host_session({ sessionId }) {
      await sleep(Number(P.get('qabusy')) || 0);
      if (!hostSess || sessionId !== hostSess.sessionId) throw '[td:host.sessionOver] That session is already over';
      const gone = Object.assign({}, hostSess, { state: 'disconnected', privacyPaused: false, hostCurtainActive: false });
      hostSess = null;
      endTransfers(sessionId);
      TD.mock.hostDisconnects += 1;
      emit('tailnet://session-state', gone);
      // The time of the timer passed during the connection, so remote access ends with it.
      if (state.host.enabled && state.host.hostDisarmAtUnix != null && state.host.hostDisarmAtUnix <= nowSeconds()) {
        Object.assign(state.host, { enabled: false, firewallRuleActive: false, hostDisarmAtUnix: null });
        emit('tailnet://host-state-changed', JSON.parse(JSON.stringify(hostDto())));
      }
      return true;
    },
    async set_host_privacy_paused({ paused, sessionId, pause }) {
      await sleep(Number(P.get('qabusy')) || 0);
      if (P.get('privacyfail') === '1') throw '[td:service.unavailable] Service unavailable';
      if (!paused && sessionId !== hostSess?.sessionId) throw '[td:host.sessionOver] That session is already over';
      if (!paused) samePause(pause);
      return !!setHostPrivacy(!!paused);
    },
    async set_allow_host_curtain({ enabled }) {
      await sleep(Number(P.get('qabusy')) || 0);
      if (P.get('curtainfail') === 'admin') throw '[td:host.adminRequired] An administrator configured this host';
      const next = !!enabled;
      state.host.allowHostCurtain = next;
      savePrefs(Object.assign({}, state.prefs, { allowHostCurtain: next }));
      // 정책 OFF = 무조건 해제 트리거 (4) · 재연결 없이 allowed 만 바뀜
      if (hostSess) {
        Object.assign(hostSess, { canHostCurtain: next, hostCurtainActive: next && !!hostSess.hostCurtainActive, hostCurtainReason: next ? null : 'disabledByHost' });
        emit('tailnet://session-state', Object.assign({}, hostSess));
      }
      if (!P.has('hostCurtain') && P.get('curtain') !== 'unsupported') {
        const all = readSessions();
        for (const info of Object.values(all)) {
          Object.assign(info, { canHostCurtain: next, hostCurtainActive: next && !!info.hostCurtainActive, hostCurtainReason: next ? null : 'disabledByHost' });
        }
        writeSessions(all);
      }
      const dto = hostDto();
      emit('tailnet://host-state-changed', JSON.parse(JSON.stringify(dto)));
      return dto;
    },
    async set_allow_hevc({ enabled }) {
      await sleep(Number(P.get('qabusy')) || 0);
      if (!state.service || !state.service.runningAsSystem) throw '[td:service.unavailable] Service unavailable';
      if (P.get('hevcfail') === 'admin') throw '[td:host.adminRequired] An administrator configured this host';
      const next = !!enabled;
      state.host.allowHevc = next;
      savePrefs(Object.assign({}, state.prefs, { allowHevc: next }));
      const dto = hostDto();
      emit('tailnet://host-state-changed', JSON.parse(JSON.stringify(dto)));
      return dto;
    },
    async get_pre_login_status() {
      const running = !!(state.service && state.service.runningAsSystem);
      return {
        preLoginAccessEnabled: running && !!state.host.preLoginAccessEnabled,
        settingsScope: running ? (state.host.settingsScope || 'user') : 'user',
        tailscaleUnattended: state.host.tailscaleUnattended || 'unavailable',
        unattendedPinConfigured: !!state.host.unattendedPinConfigured,
        allowUacControl: running && !!state.host.allowUacControl,
        serviceRunning: running,
      };
    },
    async set_host_option({ option, enabled, state: shown }) {
      await sleep(Number(P.get('qabusy')) || 0);
      if (!HOST_OPTIONS.includes(option) || typeof enabled !== 'boolean') throw 'invalid args `option` for command `set_host_option`';
      if (P.get('preffail') === '1') throw '[td:prefs.failed] Settings could not be saved';
      if (state.host.optionsNeedConfirmation) sameState(shown);
      state.host[option] = enabled;
      savePrefs(Object.assign({}, state.prefs, { [option]: enabled }));
      const dto = hostDto();
      emit('tailnet://host-state-changed', JSON.parse(JSON.stringify(dto)));
      return dto;
    },
    async set_pre_login_access({ enabled, state: shown }) {
      await sleep(Number(P.get('qabusy')) || 0);
      if (!state.service || !state.service.runningAsSystem) throw '[td:service.unavailable] Service unavailable';
      const fail = P.get('preloginfail');
      if (fail === 'cancel') throw '[td:prelogin.uacCancelled] UAC elevation cancelled';
      if (fail === 'notElevated') throw '[td:prelogin.notElevated] Administrator elevation required';
      if (fail === 'blocked') throw '[td:prelogin.policyBlocked] Tailscale UnattendedMode is blocked by policy';
      if (fail === 'tailscale') throw '[td:prelogin.tailscaleUnavailable] Tailscale Unattended configuration failed';
      if (fail === 'failed') throw '[td:prelogin.failed] Failed to update pre-login remote access';
      const want = !!enabled;
      if (want) sameState(shown);
      if (fail === 'unclear' && want) {
        TD.mock.simulateUnchecked(true);
        throw '[td:prelogin.unclear] Pre-login remote access may be on or off; check again';
      }
      // answered: only the elevated helper took too long. The service still answers, with the old value.
      if (fail === 'timeout' || fail === 'answered') {
        if (fail === 'timeout') TD.mock.simulateUnchecked(true);
        throw '[td:prelogin.timeout] Elevated configuration timed out; verify current status';
      }
      if (want) {
        if (!state.host.unattendedPinConfigured) throw '[td:prelogin.pinRequired] Set an unattended PIN first';
        if (state.host.tailscaleUnattended === 'blockedByPolicy') throw '[td:prelogin.policyBlocked] Tailscale UnattendedMode is blocked by policy';
        if (state.host.tailscaleUnattended === 'disabled') state.host.tailscaleUnattended = 'enabled';
        state.host.enabled = true;
        state.host.allowUacControl = true;
        state.host.uacControlReady = true;
        state.host.preLoginAccessEnabled = true;
        state.host.settingsScope = 'admin';
      } else {
        state.host.preLoginAccessEnabled = false;
        state.host.settingsScope = 'user';
        // Never force-disable Tailscale unattended or allowUacControl.
      }
      const dto = hostDto();
      emit('tailnet://host-state-changed', JSON.parse(JSON.stringify(dto)));
      return dto;
    },
    async enable_tailscale_unattended() {
      await sleep(Number(P.get('qabusy')) || 0);
      const fail = P.get('tsfail');
      if (fail === 'cancel') throw '[td:prelogin.uacCancelled] UAC elevation cancelled';
      if (fail === 'timeout') throw '[td:prelogin.timeout] Elevated configuration timed out; verify current status';
      if (fail === 'blocked' || state.host.tailscaleUnattended === 'blockedByPolicy') {
        throw '[td:prelogin.policyBlocked] Tailscale UnattendedMode is blocked by policy';
      }
      if (fail === 'unavailable') throw '[td:prelogin.tailscaleUnavailable] Tailscale Unattended configuration failed';
      state.host.tailscaleUnattended = 'enabled';
      const dto = hostDto();
      emit('tailnet://host-state-changed', JSON.parse(JSON.stringify(dto)));
      return dto;
    },
    /* ---------- v1.2 수동 업데이트 확인 (설정 → 정보 직접 클릭 시 1회 · 자동 호출 없음) ---------- */
    async check_for_update({ lang }) {
      if (P.has('sessionId')) throw 'Launcher required';
      const normLang = ['ko', 'en', 'zh', 'ja'].includes(lang) ? lang : 'en';
      const downloadUrl = 'https://shrimpdev.win/' + normLang + '/programs/tailnet-desk/';
      TD.mock.updateChecks.push({ lang: lang || null, resolvedLang: normLang });
      await sleep(TD.mock.updateDelay || Number(P.get('qabusy')) || 0);
      const mode = TD.mock.updateMode || 'upToDate';
      if (mode === 'error') throw '[td:update.failed] Update check failed';
      if (mode === 'busy') throw '[td:update.busy] Update check already in progress';
      if (mode === 'cooldown') throw '[td:update.cooldown] Please wait before checking again';
      if (mode === 'available') {
        const sampleNotes = {
          ko: ['HEVC(H.265) 하드웨어 인코딩 지원 추가', '재부팅 후 로그인 전 원격 접속 1클릭 설정 지원', '보안 화면 및 다중 모니터 안정성 개선'],
          en: ['Added HEVC (H.265) hardware encoding support', 'Added 1-click pre-login remote access setup after reboot', 'Improved secure desktop and multi-monitor stability'],
          zh: ['新增 HEVC (H.265) 硬件编码支持', '新增重启后登录前远程访问一键配置', '改进安全桌面和多显示器稳定性'],
          ja: ['HEVC (H.265) ハードウェアエンコードに対応', '再起動後のサインイン前リモート接続のワンクリック設定を追加', 'セキュアデスクトップとマルチモニターの安定性を向上'],
        };
        const base = {
          status: 'updateAvailable',
          currentVersion: '1.4.4',
          latestVersion: '1.4.5',
          date: '2026-12-21',
          notes: sampleNotes[normLang],
          downloadUrl,
        };
        return Object.assign(base, TD.mock.updatePayload || {}, { downloadUrl });
      }
      const base = {
        status: 'upToDate',
        currentVersion: '1.4.4',
        latestVersion: '1.4.4',
        date: '2026-12-21',
        notes: [],
        downloadUrl,
      };
      return Object.assign(base, TD.mock.updatePayload || {}, { downloadUrl });
    },
    async open_update_download_page({ lang }) {
      if (P.has('sessionId')) throw 'Launcher required';
      if (TD.mock.updateOpenFail) throw '[td:update.openFailed] Failed to open download page';
      const normLang = ['ko', 'en', 'zh', 'ja'].includes(lang) ? lang : 'en';
      const url = 'https://shrimpdev.win/' + normLang + '/programs/tailnet-desk/';
      TD.mock.updateDownloads.push({ lang: normLang, url });
      return null;
    },
    /* ---------- v1.1.0: 원격 해상도 (목록 → 적용 → 15초 안에 유지/되돌리기 → 원본 복원) ---------- */
    async list_remote_display_modes({ sessionId, monitorId }) {
      if (!liveViewer(sessionId).capabilities.includes('displayMode')) throw 'Unsupported or unauthorized command';
      await sleep(Number(P.get('qabusy')) || 60);
      // 왕복 지연 뒤의 상태로 답함 (그 사이 다른 요청이 해상도를 바꿨을 수 있음)
      const info = liveViewer(sessionId);
      const requestId = newRequestId();
      const fail = (code) => ({ requestId, monitorId, current: null, original: null, modes: [], ok: false, code });
      if (info.privacyPaused) return fail('privacyPaused');
      const st = modeState(info, monitorId);
      if (!st) return fail('unknownMonitor');
      TD.mock.modeLists += 1;
      return { requestId, monitorId, current: st.current, original: st.original, modes: modeList(st), ok: true, code: null };
    },
    async set_remote_display_mode({ sessionId, monitorId, width, height, refreshHz }) {
      const info = liveViewer(sessionId);
      const requestId = newRequestId();
      if (!info.capabilities.includes('displayMode')) throw 'Unsupported or unauthorized command';
      const st = modeState(info, monitorId);
      const block = modeBlock(info) || (!st ? 'unknownMonitor' : null);
      if (block) return modeResult(info, { requestId, monitorId, ok: false, code: block }, st);
      if (pendingModes.has(sessionId)) return modeResult(info, { requestId, monitorId, ok: false, code: 'pendingConfirm' }, st);
      const target = modeList(st).find((m) => m.width === width && m.height === height && m.refreshHz === refreshHz);
      if (!target) return modeResult(info, { requestId, monitorId, ok: false, code: 'unsupportedMode' }, st);
      if (P.get('modefail') === '1' || TD.mock.modeFail) return modeResult(info, { requestId, monitorId, ok: false, code: 'applyFailed' }, st);
      const previous = st.current;
      if (!st.original) st.original = previous; // 세션 시작 전 원본은 최초 1회만 저장
      st.current = target;
      applyMode(info, monitorId);
      const timer = setTimeout(() => {
        // 15초(?confirmMs=) 안에 확정하지 않으면 호스트가 직전 해상도로 되돌림
        const cur = getSession(sessionId), pending = pendingModes.get(sessionId);
        if (!pending || pending.requestId !== requestId) return;
        pendingModes.delete(sessionId);
        if (!cur) return;
        const now = modeState(cur, monitorId);
        if (!now) { modeResult(cur, { requestId, monitorId, ok: false, code: 'unknownMonitor' }, null); return; } // removed by another window
        now.current = pending.previous;
        applyMode(cur, monitorId);
        modeResult(cur, { requestId, monitorId, ok: false, reverted: true, code: 'confirmTimeout' }, now);
      }, CONFIRM_MS);
      pendingModes.set(sessionId, { requestId, monitorId, previous, timer });
      TD.mock.modeSets.push({ sessionId, monitorId, width, height, refreshHz });
      return modeResult(info, { requestId, monitorId, ok: true, pendingConfirm: true, confirmSecs: CONFIRM_SECS }, st);
    },
    async confirm_remote_display_mode({ sessionId, monitorId, requestId }) {
      const info = liveViewer(sessionId);
      const st = modeState(info, monitorId), pending = pendingModes.get(sessionId);
      if (!st) return modeResult(info, { requestId, monitorId, ok: false, code: 'unknownMonitor' }, st);
      // 일시 거절(QA): 호스트는 아무것도 바꾸지 않았고 15초 타이머도 계속 감
      if (TD.mock.confirmFail) return modeResult(info, { requestId, monitorId, ok: false, code: TD.mock.confirmFail }, st);
      if (!pending || pending.requestId !== requestId || pending.monitorId !== monitorId) return modeResult(info, { requestId, monitorId, ok: false, reverted: true, code: 'confirmTimeout' }, st);
      clearTimeout(pending.timer);
      pendingModes.delete(sessionId);
      return modeResult(info, { requestId, monitorId, ok: true }, st);
    },
    async revert_remote_display_mode({ sessionId, monitorId, requestId, restoreOriginal }) {
      const info = liveViewer(sessionId);
      const st = modeState(info, monitorId), pending = pendingModes.get(sessionId);
      const block = modeBlock(info) || (!st ? 'unknownMonitor' : null);
      if (block) return modeResult(info, { requestId, monitorId, ok: false, code: block }, st);
      if (TD.mock.confirmFail && !restoreOriginal) return modeResult(info, { requestId, monitorId, ok: false, code: TD.mock.confirmFail }, st);
      if (restoreOriginal) {
        if (pending && pending.monitorId === monitorId) { clearTimeout(pending.timer); pendingModes.delete(sessionId); }
        if (st.original) { st.current = st.original; st.original = null; applyMode(info, monitorId); }
        return modeResult(info, { requestId, monitorId, ok: true, reverted: true }, st);
      }
      if (!pending || pending.requestId !== requestId || pending.monitorId !== monitorId) return modeResult(info, { requestId, monitorId, ok: false, code: 'confirmTimeout' }, st);
      clearTimeout(pending.timer);
      pendingModes.delete(sessionId);
      st.current = pending.previous;
      applyMode(info, monitorId);
      return modeResult(info, { requestId, monitorId, ok: true, reverted: true }, st);
    },
    /* ---------- v1.1.0: 호스트 화면 가리기 (뷰어 → 원격 호스트의 실제 모니터를 검게) ---------- */
    async set_remote_host_curtain({ sessionId, enabled }) {
      const info = liveViewer(sessionId);
      if (!info.capabilities.includes('hostCurtain')) throw 'Unsupported or unauthorized command';
      await sleep(Number(P.get('qabusy')) || 0);
      const requestId = newRequestId();
      const want = !!enabled;
      const reason = !want ? null
        : !info.canHostCurtain ? (info.hostCurtainReason || curtainBlock())
          : info.viewOnly ? 'viewOnly'
            : info.privacyPaused ? 'privacyPaused'
              : info.displayState !== 'ready' || info.activeDesktop !== 'default' ? 'secureDesktop'
                : TD.mock.curtainFail || null;
      const next = updateSession(sessionId, { hostCurtainActive: want && !reason });
      TD.mock.curtainSets.push({ sessionId, enabled: want, active: next.hostCurtainActive });
      emitCurtain(next, reason);
      return { requestId, active: next.hostCurtainActive, allowed: !!next.canHostCurtain, reason };
    },
    /* ---------- v1.3 Wave 2 동결 계약 (17개 커맨드) ---------- */
    async set_auto_lock_on_disconnect({ enabled }) {
      await sleep(Number(P.get('qabusy')) || 0);
      state.host.autoLockOnDisconnect = !!enabled;
      pushSecurityLog({ event: 'autoLockChanged', detail: enabled ? 'enabled' : 'disabled' });
      const dto = hostDto();
      emit('tailnet://host-state-changed', JSON.parse(JSON.stringify(dto)));
      return dto;
    },
    async set_host_disarm_at({ disarmAtUnix }) {
      await sleep(Number(P.get('qabusy')) || 0);
      const val = disarmAtUnix == null ? null : Math.floor(Number(disarmAtUnix));
      if (val != null && (!Number.isFinite(val) || val <= 0)) throw '[td:host.invalidDisarmTime] Choose a time in the future';
      state.host.hostDisarmAtUnix = val;
      pushSecurityLog({ event: 'disarmTimerChanged', detail: val ? 'enabled' : 'disabled' });
      const dto = hostDto();
      emit('tailnet://host-state-changed', JSON.parse(JSON.stringify(dto)));
      return dto;
    },
    async set_allow_ghost_pointer({ enabled }) {
      await sleep(Number(P.get('qabusy')) || 0);
      const next = !!enabled;
      state.host.allowGhostPointer = next;
      const all = readSessions();
      for (const info of Object.values(all)) info.ghostPointerEnabled = next;
      writeSessions(all);
      const dto = hostDto();
      emit('tailnet://host-state-changed', JSON.parse(JSON.stringify(dto)));
      return dto;
    },
    async set_peer_view_only({ peerId, viewOnlyOnly }) {
      if (P.has('sessionId')) throw 'Launcher required';
      if (!supportsRemember || P.get('rulefail') === '1') throw '[td:peer.policyUnavailable] Access rule could not be saved';
      const data = deviceData();
      const prev = data.host.peerRules.find((rule) => currentRule(rule, peerId));
      const p = state.tailnet.peers.find((x) => x.peerId === peerId);
      if (viewOnlyOnly && !p && !prev) throw 'peer not verified in current tailnet: ' + peerId;
      const nextCap = !!viewOnlyOnly;
      const policy = prev ? prev.policy : 'default';
      TD.mock.accessCalls.push({ cmd: 'set_peer_view_only', peerId, viewOnlyOnly: nextCap });
      data.host.peerRules = data.host.peerRules.filter((rule) => !currentRule(rule, peerId));
      if (policy !== 'default' || nextCap) {
        data.host.peerRules.push({
          network: state.tailnet.tailnetName, peerId,
          peerName: p ? p.hostName : (prev?.peerName || peerId),
          peerIp: p ? p.tailscaleIp : (prev?.peerIp || ''),
          policy,
          viewOnlyOnly: nextCap,
          updatedAtUnix: nowSeconds(),
        });
      }
      let endedSession = false;
      if (nextCap && hostSess && hostSess.peerId === peerId && !hostSess.viewOnly) {
        const gone = Object.assign({}, hostSess, { state: 'disconnected', privacyPaused: false, hostCurtainActive: false });
        hostSess = null;
        endedSession = true;
        emit('tailnet://session-state', gone);
      }
      pushSecurityLog({
        event: 'peerViewOnlyChanged',
        peerId,
        peerName: p ? p.hostName : (prev?.peerName || peerId),
        peerIp: p ? p.tailscaleIp : (prev?.peerIp || ''),
        detail: nextCap ? 'enabled' : 'disabled',
      });
      return { deviceAccess: enforceInbound(data), endedSession }; // PeerViewOnlyResult in device_access.rs
    },
    async get_security_log() {
      return { entries: securityLog.slice() };
    },
    async clear_security_log() {
      securityLog = [{
        id: nextLogId++,
        tsUnix: nowSeconds(),
        bucket: 'access',
        event: 'cleared',
        peerId: '',
        peerName: '이 PC',
        peerIp: '',
        detail: '',
        count: 1,
      }];
      return { entries: securityLog.slice() };
    },
    async get_diag_summary() {
      const exportLines = [
        '# TailnetDesk 진단 요약 (v1.4.4)',
        '# 제외됨: 개인정보, 경로, IP, PIN, 클립보드',
        '',
        ...diagEntries.map((d) => `[${new Date(d.tsUnix * 1000).toISOString().slice(11, 16)}] ${d.rawCode}`),
      ];
      return {
        bytesUsed: 4096,
        bytesCap: 262144,
        entries: diagEntries.slice(),
        exportText: exportLines.join('\n'),
        ...(state.hardwareEncoder.maxFailures ? { gpuBreaker: {
          consecutiveFailures: state.hardwareEncoder.consecutiveFailures,
          maxFailures: state.hardwareEncoder.maxFailures,
          gpuAllowed: state.hardwareEncoder.gpuAllowed,
          autoRecovered: state.hardwareEncoder.autoRecovered,
        } } : {}),
      };
    },
    async export_diag_summary_txt() {
      TD.mock.diagExports += 1;
      if (P.get('diagcancel') === '1') return { savedPathLabel: '', cancelled: true };
      return { savedPathLabel: '문서\\tailnetdesk-diag-summary.txt', cancelled: false };
    },
    async get_totp_status() {
      return Object.assign({}, state.host.totpStatus);
    },
    async start_totp_setup() {
      const secretBase32 = genBase32();
      const hostName = state.tailnet.selfHostName || 'TailnetDesk';
      const otpauthUri = 'otpauth://totp/TailnetDesk:' + encodeURIComponent(hostName) + '?secret=' + secretBase32 + '&issuer=TailnetDesk';
      return { secretBase32, otpauthUri, qrSvg: mockQrSvg(otpauthUri) };
    },
    async confirm_totp_setup({ secretBase32, code, mode }) {
      const cleanSecret = String(secretBase32 || '').replace(/[\s-]+/g, '').toUpperCase();
      if (!/^[A-Z2-7]{26,}$/.test(cleanSecret)) throw 'Invalid Base32 secret';
      const cleanCode = String(code || '').replace(/\s+/g, '');
      if (!/^\d{6}$/.test(cleanCode) || cleanCode === '000000') throw '[td:totp.invalidCode] OTP code does not match';
      const nextMode = camelAuthMode(mode);
      state.host.totpStatus = { configured: true, mode: nextMode, updatedAtUnix: nowSeconds() };
      pushSecurityLog({ event: 'totpConfigured', detail: nextMode });
      emit('tailnet://host-state-changed', JSON.parse(JSON.stringify(hostDto())));
      return Object.assign({}, state.host.totpStatus);
    },
    async set_unattended_auth_mode({ mode }) {
      const nextMode = camelAuthMode(mode);
      if (nextMode !== 'pinOnly' && !state.host.totpStatus.configured) {
        throw '[td:totp.notConfigured] Set up OTP before requiring it';
      }
      state.host.totpStatus = Object.assign({}, state.host.totpStatus, { mode: nextMode, updatedAtUnix: nowSeconds() });
      pushSecurityLog({ event: 'unattendedAuthChanged', detail: nextMode });
      emit('tailnet://host-state-changed', JSON.parse(JSON.stringify(hostDto())));
      return Object.assign({}, state.host.totpStatus);
    },
    async disable_totp() {
      state.host.totpStatus = { configured: false, mode: 'pinOnly', updatedAtUnix: nowSeconds() };
      pushSecurityLog({ event: 'totpDisabled', detail: '' });
      emit('tailnet://host-state-changed', JSON.parse(JSON.stringify(hostDto())));
      return Object.assign({}, state.host.totpStatus);
    },
    async issue_one_time_code({ ttlSecs, viewOnly }) {
      openGate();
      const ttl = Math.max(60, Math.min(86400, Math.floor(Number(ttlSecs) || 7200)));
      const now = nowSeconds();
      const code = genOtc();
      const item = {
        id: 'otc-' + (otcSeq++),
        code,
        hint: code.slice(0, 4) + '-••••',
        viewOnly: !!viewOnly,
        createdAtUnix: now,
        expiresAtUnix: now + ttl,
      };
      pruneOtc();
      otcList.unshift(item);
      pushSecurityLog({ event: 'oneTimeCodeIssued', detail: item.viewOnly ? 'viewOnly' : 'control' });
      emit('tailnet://host-state-changed', JSON.parse(JSON.stringify(hostDto())));
      return {
        summary: { id: item.id, hint: item.hint, viewOnly: item.viewOnly, createdAtUnix: item.createdAtUnix, expiresAtUnix: item.expiresAtUnix },
        code,
      };
    },
    async list_one_time_codes() {
      openGate();
      return { codes: otcSummaries() };
    },
    async revoke_one_time_code({ id }) {
      openGate();
      otcList = pruneOtc().filter((item) => item.id !== id);
      pushSecurityLog({ event: 'oneTimeCodeRevoked', detail: '' });
      emit('tailnet://host-state-changed', JSON.parse(JSON.stringify(hostDto())));
      return { codes: otcSummaries() };
    },
    async send_pointer_ping({ sessionId, monitorId, normX, normY }) {
      const info = getSession(sessionId);
      if (!info || info.state !== 'connected') throw 'Session ended';
      if (info.privacyPaused || info.displayState !== 'ready') throw 'Pointer ping unavailable';
      if (info.ghostPointerEnabled === false) throw '[td:pointer.unsupported] Host does not show a ghost pointer';
      const nx = Math.max(0, Math.min(10000, Math.round(Number(normX) || 0)));
      const ny = Math.max(0, Math.min(10000, Math.round(Number(normY) || 0)));
      TD.mock.pointerPings.push({ sessionId, monitorId, normX: nx, normY: ny, at: Date.now() });
      return true;
    },
    async get_settings_access() {
      const sa = state.host.settingsAccess;
      sa.hostUnix = nowSeconds();
      syncWeakenGate();
      return JSON.parse(JSON.stringify(sa));
    },
    async get_settings_protection() {
      const sa = state.host.settingsAccess;
      sa.hostUnix = nowSeconds();
      syncWeakenGate();
      return { policy: Object.assign({}, sa.policy), access: JSON.parse(JSON.stringify(sa)) };
    },
    async set_settings_protection({ expectedRevision, remote, local, fromService }) {
      const sa = state.host.settingsAccess;
      sameSide(fromService);
      if (expectedRevision !== sa.policy.revision) {
        throw '[td:settings.revisionConflict] Settings changed concurrently. Refresh and retry';
      }
      if (local && local !== 'off' && !sa.localAuthSupported) {
        throw '[td:settings.serviceRequired] Local settings authentication requires the Windows service';
      }
      const next = { schemaVersion: 1, revision: sa.policy.revision + 1, remote: remote || 'allowAll', local: local || 'off' };
      sa.hostUnix = nowSeconds();
      // Only a real change ends the unlocks. Then the new policy asks at once.
      if (next.remote !== sa.policy.remote || next.local !== sa.policy.local) {
        sa.policy = next;
        dropUnlock(sa);
        pushSecurityLog({ event: 'settingsProtectionChanged', detail: '' });
      }
      emit('tailnet://host-state-changed', JSON.parse(JSON.stringify(hostDto())));
      return { policy: Object.assign({}, sa.policy), access: JSON.parse(JSON.stringify(sa)) };
    },
    async unlock_settings({ pin, otp, fromService, pause }) {
      sameSide(fromService);
      samePause(pause != null && !hostSess?.privacyPaused ? -1 : pause); // over as well once it is resumed
      const sa = state.host.settingsAccess;
      if (otp && String(otp).replace(/[\s-]/g, '') === '000000') {
        throw '[td:settings.invalidOtp] OTP code does not match';
      }
      if (pin && String(pin).trim() === '000000') {
        throw '[td:settings.invalidCredentials] PIN or OTP does not match';
      }
      const remote = hostSess?.state === 'connected' && !hostSess.privacyPaused ? hostSess.sessionId : null;
      const prior = settingsProof?.remote === remote ? settingsProof : null;
      settingsProof = { remote, pin: !!pin || !!prior?.pin, totp: !!otp || !!prior?.totp };
      sa.gate = { state: 'allowed' };
      sa.leaseActive = true;
      sa.hostUnix = nowSeconds();
      pushSecurityLog({ event: 'settingsUnlockOk', detail: 'local' });
      emit('tailnet://host-state-changed', JSON.parse(JSON.stringify(hostDto())));
      return JSON.parse(JSON.stringify(sa));
    },
    async lock_settings() {
      const sa = state.host.settingsAccess;
      dropUnlock(sa);
      sa.hostUnix = nowSeconds();
      emit('tailnet://host-state-changed', JSON.parse(JSON.stringify(hostDto())));
      return JSON.parse(JSON.stringify(sa));
    },
    async recover_settings_protection({ clearCredentials, fromService }) {
      sameSide(fromService);
      const sa = state.host.settingsAccess;
      state.host.enabled = false;
      sa.policy = { schemaVersion: 1, revision: sa.policy.revision + 1, remote: 'allowAll', local: 'off' };
      dropUnlock(sa);
      // ?recoverpin=works : the service can read the PIN again and keeps it, once.
      const pinKept = P.get('recoverpin') === 'works' && clearCredentials && !TD.mock.pinKeptOnce;
      if (pinKept) TD.mock.pinKeptOnce = true;
      if (clearCredentials && !pinKept) {
        state.host.unattendedPinConfigured = false;
        state.host.totpStatus = { configured: false, mode: 'pinOnly', updatedAtUnix: nowSeconds() };
      }
      sa.hostUnix = nowSeconds();
      pushSecurityLog({ event: 'settingsProtectionRecovered', detail: clearCredentials ? 'clearCredentials' : 'policyOnly' });
      emit('tailnet://host-state-changed', JSON.parse(JSON.stringify(hostDto())));
      if (pinKept) throw '[td:settings.recoveryPinWorks] Settings protection recovered; the unattended PIN was kept';
      return { policy: Object.assign({}, sa.policy), access: JSON.parse(JSON.stringify(sa)) };
    },
  };


  /* ---------- v1.1.0 원격 해상도 · 가리기 공용 ---------- */
  const pendingModes = new Map(); // sessionId → { requestId, monitorId, previous, timer } (미확정 변경은 세션당 1건)
  const newRequestId = () => crypto.randomUUID().replaceAll('-', '');
  const sameMode = (a, b) => !!a && !!b && a.width === b.width && a.height === b.height && a.refreshHz === b.refreshHz;
  function liveViewer(sessionId) {
    const info = getSession(sessionId);
    if (!info || info.state !== 'connected') throw 'Session ended';
    if (P.get('sessionId') === sessionId && !myLabel(sessionId)) throw 'Wrong viewer';
    return info;
  }
  /* 모니터별 { native, current, original } — native 는 물리 최대, original 은 최초 변경 전 모드(변경 전에는 null) */
  function modeState(info, monitorId) {
    const mon = info.monitors.find((m) => m.id === monitorId);
    if (!mon) return null;
    info.modeState = info.modeState || {};
    if (!info.modeState[monitorId]) {
      const hz = mon.width >= 2560 ? 144 : 60;
      const mode = { width: mon.width, height: mon.height, refreshHz: hz };
      info.modeState[monitorId] = { native: mode, current: mode, original: null };
    }
    return info.modeState[monitorId];
  }
  // 흔한 Windows 모드표 — 물리 해상도 이하만, 면적 → 가로 내림차순, 최대 64개 (계약 §3 Feature 1)
  // 크기마다 1개: 현재 크기는 현재 모드 그대로, 그 외는 60Hz (display_mode.rs sorted_modes 와 같은 규칙)
  // &rawmodes=1 은 주사율별로 중복된 구버전 호스트 목록 — 뷰어가 스스로 크기별로 합치는지 확인용
  const RAW_MODES = P.get('rawmodes') === '1';
  const MODE_TABLE = [[3840, 2160], [2560, 1600], [2560, 1440], [2560, 1080], [1920, 1200], [1920, 1080], [1680, 1050], [1600, 1200], [1600, 900], [1440, 900], [1366, 768], [1280, 1024], [1280, 800], [1280, 720], [1024, 768], [800, 600], [640, 480]];
  function modeList(st) {
    const out = new Map();
    const add = (width, height, refreshHz) => out.set(width + 'x' + height + (RAW_MODES ? '@' + refreshHz : ''), { width, height, refreshHz });
    for (const [w, hh] of [[st.native.width, st.native.height]].concat(MODE_TABLE)) {
      if (w > st.native.width || hh > st.native.height) continue;
      if (RAW_MODES && (st.native.refreshHz > 60 || w >= 1280)) add(w, hh, Math.max(144, st.native.refreshHz));
      add(w, hh, 60);
      if (RAW_MODES && w <= 1280) add(w, hh, 75);
    }
    add(st.current.width, st.current.height, st.current.refreshHz);
    return Array.from(out.values())
      .sort((a, b) => b.width * b.height - a.width * a.height || b.width - a.width || b.refreshHz - a.refreshHz).slice(0, 64);
  }
  const modeBlock = (info) => (info.viewOnly ? 'viewOnly' : info.privacyPaused ? 'privacyPaused'
    : info.displayState !== 'ready' || info.activeDesktop !== 'default' ? 'secureDesktop' : null);
  /* 새 해상도를 세션(창 간 공유)과 화면 생성기에 반영 → MonitorLayoutChanged 처럼 session-state + 키프레임 */
  function applyMode(info, monitorId) {
    const st = info.modeState[monitorId];
    const monitors = info.monitors.map((m) => (m.id === monitorId ? Object.assign({}, m, { width: st.current.width, height: st.current.height }) : m));
    const next = updateSession(info.sessionId, { monitors, modeState: info.modeState, epoch: (info.epoch || 1) + 1 });
    Object.assign(info, { monitors: next.monitors, epoch: next.epoch });
    for (const scr of screensOf(info.sessionId)) {
      scr.info.monitors = next.monitors;
      if (scr.monId === monitorId) { scr.setMonitor(monitorId); notifyFrame(scr); }
    }
  }
  /* DisplayModeResultDto + 같은 내용의 tailnet://display-mode-changed */
  function modeResult(info, part, st) {
    if (st && info.modeState) saveSession(Object.assign(getSession(info.sessionId) || info, { modeState: info.modeState }));
    const result = Object.assign({ ok: false, pendingConfirm: false, confirmSecs: 0, reverted: false, code: null }, part, {
      hasOriginal: !!(st && st.original && !sameMode(st.original, st.current)), current: st ? st.current : null,
    });
    emit('tailnet://display-mode-changed', Object.assign({ sessionId: info.sessionId }, result));
    return result;
  }
  /* 미확정 변경 즉시 롤백 (계약: pending 만 되돌리고 확정된 모드는 유지)
   * code 없음 = 세션 종료(정리만) · 'silent' = 재연결 유예(연결이 없어 통보 불가) · 그 외 = 되돌리고 그 코드로 통보(가림 등) */
  function dropPending(sessionId, code) {
    const pending = pendingModes.get(sessionId);
    if (!pending) return;
    clearTimeout(pending.timer);
    pendingModes.delete(sessionId);
    const info = getSession(sessionId);
    if (!info || !code) return;
    const st = modeState(info, pending.monitorId);
    if (!st) return;
    st.current = pending.previous;
    applyMode(info, pending.monitorId);
    if (code !== 'silent') modeResult(info, { requestId: pending.requestId, monitorId: pending.monitorId, ok: false, reverted: true, code }, st);
  }
  // `pause` is the number of the latest pause. It stays after a resume. ?hostpause=legacy: a service without numbers.
  let pauses = 0;
  function numberPause(hs) { if (P.get('hostpause') !== 'legacy') hs.pause = ++pauses; } // every pause, also of what is paused already
  function samePause(pause) {
    if (pause != null && hostSess?.pause !== pause) throw '[td:host.stateChanged] That pause is over';
  }
  /* 이 PC 로 들어온 수신 세션의 '클라이언트 화면 가리기' — 켜면 Feature 2 커튼을 먼저 해제 */
  function setHostPrivacy(paused) {
    if (!hostSess) return null;
    if (paused) numberPause(hostSess);
    const lifted = paused && hostSess.hostCurtainActive;
    Object.assign(hostSess, { privacyPaused: paused, hostCurtainActive: lifted ? false : !!hostSess.hostCurtainActive });
    if (lifted) hostSess.hostCurtainReason = 'privacyPaused';
    if (paused) endTransfers(hostSess.sessionId);
    emit('tailnet://session-state', Object.assign({}, hostSess));
    return hostSess;
  }

  function savePrefs(next, { monitorBarCollapsed } = {}) {
    const wasEnabled = state.prefs.clipboardAutoSync;
    // Only the dedicated setter may change this, even before another window's storage event arrives.
    monitorBarCollapsed ??= storedPrefs()?.monitorBarCollapsed ?? state.prefs.monitorBarCollapsed;
    state.prefs = normPrefs({ ...next, monitorBarCollapsed });
    state.prefs.revision = ++prefsRevision;
    if (wasEnabled && !state.prefs.clipboardAutoSync) {
      const sessions = readSessions();
      for (const info of Object.values(sessions)) info.clipboardAutoSync = false;
      writeSessions(sessions);
    }
    try { localStorage.setItem(PKEY, JSON.stringify(state.prefs)); } catch (e) { /* 무시 */ }
    emitPrefs();
    return state.prefs;
  }

  // Use the native attempt ceiling, with an accelerated clock for browser tests.
  function simulateReconnect(sessionId, opts) {
    const o = opts || {};
    const sid = sessionId || P.get('sessionId');
    const max = 26, okAt = o.okAt || 3, ms = o.ms || 900;
    let n = 0;
    const step = () => {
      if (getSession(sid)?.state === 'disconnected') return;
      n += 1;
      if (n > max || (o.reason && n >= okAt)) { updateSession(sid, { state: 'disconnected', reconnectAttempt: 0, reconnectMax: max, reconnectReason: o.reason || null }); return; }
      if (!o.fail && n >= okAt) { updateSession(sid, { state: 'connected', reconnectAttempt: 0, reconnectMax: max, reconnectReason: null }); screensOf(sid).forEach((x) => { x.forceKey = true; notifyFrame(x); }); return; }
      // 유예 진입: 미확정 해상도는 즉시 되돌리고 호스트 화면 가리기는 해제 (계약 §3 Feature 1 · 2)
      if (n === 1) { dropPending(sid, 'silent'); endTransfers(sid); }
      updateSession(sid, { state: 'reconnecting', reconnectAttempt: n, reconnectMax: max, hostCurtainActive: false });
      setTimeout(step, ms);
    };
    step();
  }

  function checkSentFile(sessionId, transferId, capability, outdated) {
    const info = getSession(sessionId);
    if (!myLabel(sessionId) || info?.state !== 'connected') throw 'Session unavailable';
    if (!info.capabilities.includes(capability)) throw outdated;
    if (info.viewOnly || info.displayState !== 'ready' || info.activeDesktop !== 'default') throw 'File receive requires control';
    const x = transfers.get(transferId);
    if (!x || x.isHost || x.sessionId !== sessionId || x.direction !== 'send' || x.state !== 'done') throw 'Unknown transfer';
  }

  // The app refuses a value of a wrong type before the command runs.
  const FLAGS = new Set(['enabled', 'allow', 'remember', 'hidden', 'locked', 'paused', 'viewOnly', 'viewOnlyOnly', 'restoreOriginal', 'clearCredentials']);
  const isId = (v) => Number.isInteger(v) && v >= 0;
  const fits = (key, v) => (FLAGS.has(key) ? typeof v === 'boolean'
    : key === 'monitorId' ? v == null || isId(v)
      : key === 'monitorIds' ? v == null || (Array.isArray(v) && v.every(isId))
        : key === 'peerIds' ? Array.isArray(v)
          : key === 'state' ? v == null || typeof v === 'string' : true);
  // The app refuses these from a viewer window. The wiring test compares the list with the commands of the app.
  const MAIN_ONLY = new Set([
    'acknowledge_service_receipt',
    'check_for_update', 'clear_security_log', 'confirm_totp_setup', 'connect_peer', 'copy_text', 'disable_totp', 'disconnect_host_session',
    'enable_tailscale_unattended', 'export_diag_summary_txt', 'forget_device', 'get_app_state', 'get_device_access', 'get_diag_summary',
    'get_pending_approvals', 'get_pre_login_status', 'get_security_log', 'get_service_status', 'get_settings_access', 'get_settings_protection',
    'get_totp_status', 'get_virtual_display_status', 'install_virtual_display', 'issue_one_time_code', 'list_one_time_codes', 'lock_settings',
    'open_update_download_page', 'recover_settings_protection', 'refresh_peers', 'remember_device', 'respond_approval', 'revoke_one_time_code',
    'revoke_remembered_device', 'set_allow_ghost_pointer', 'set_allow_hevc', 'set_allow_host_curtain', 'set_allow_uac_control',
    'set_auto_lock_on_disconnect', 'set_auto_start', 'set_default_inbound_policy', 'set_hidden_peers', 'set_host_disarm_at', 'set_host_enabled',
    'set_host_firewall', 'set_host_option', 'set_host_privacy_paused', 'set_peer_alias', 'set_peer_hidden', 'set_peer_inbound_policy', 'set_peer_locked',
    'set_peer_tag_policy', 'set_peer_view_only', 'set_pre_login_access', 'set_remember_policy', 'set_settings_protection', 'set_unattended_auth_mode',
    'set_unattended_pin', 'start_totp_setup', 'trust_peer_fingerprint', 'revoke_peer_fingerprint', 'unlock_settings',
  ]);
  async function invoke(cmd, args = {}) {
    const fn = handlers[cmd];
    if (!fn) throw 'unknown command: ' + cmd;
    if (viewerId && MAIN_ONLY.has(cmd)) throw 'Launcher required';
    // These have an answer of their own for a viewer window.
    if (viewerId && ['pick_file_receive_dir', 'set_file_receive_dir', 'open_downloads_folder'].includes(cmd)) throw '[td:file.pickerUnavailable] Cannot open file picker';
    if (viewerId && ['add_virtual_monitor', 'remove_virtual_monitor'].includes(cmd) && !args.sessionId) throw '[td:vdd.policyDisabled] Display change unavailable';
    if (viewerId && cmd === 'cancel_connect') return false;
    const wrong = Object.keys(args).find((key) => !fits(key, args[key]));
    if (wrong) throw 'invalid args `' + wrong + '` for command `' + cmd + '`';
    const r = await fn(args);
    return r && typeof r === 'object' && !(r instanceof ArrayBuffer) ? JSON.parse(JSON.stringify(r)) : r;
  }

  TD.mock = {
    shownReceipts: new Set(),
    MAIN_ONLY, invoke, listen, emit, runs: [], windowMoves: [], scenario, simulateApproval, simulateReconnect, pendingWindow: null, downloadsOpened: 0, lastOpen: null,
    folderOpened: [], pathCopied: [], remoteRevealed: [], revealDelay: 0, revealError: null, remoteCopied: [], remoteDrops: [], draggedOut: [], handOffDelay: 0, handOffError: null, _label: null,
    get clipboardSync() { return Object.fromEntries(Object.entries(readSessions()).map(([id, info]) => [id, info.clipboardAutoSync])); },
    vddResult: null, waitFrame: P.get('waitFrame') === '1', keyRequests: 0, sasRequests: 0,
    cancels: [], pendingQueries: 0, picks: 0, vddAdds: [],
    // v1.1.0
    hostDisconnects: 0, modeLists: 0, modeSets: [], modeFail: false, curtainSets: [], curtainFail: null, confirmMs: CONFIRM_MS,
    confirmFail: null, hiddenCalls: [], accessCalls: [], codecCalls: [],
    // v1.2 수동 업데이트 확인 테스트 훅
    updateChecks: [], updateDownloads: [], updateMode: P.get('update') || 'upToDate', updateDelay: Number(P.get('updatedelay')) || 0, updatePayload: null, updateOpenFail: false,
    // v1.3 테스트 훅
    pointerPings: [], diagExports: 0, peerAuthPolicy: {},
    simulateFrameReady(monitorId) { emit('tailnet://frame-ready', { sessionId: P.get('sessionId'), monitorId }); },
    simulateHostCursorState(sessionId, monitorId, bakedInVideo, shape) {
      const sid = sessionId || P.get('sessionId');
      const payload = {
        sessionId: sid,
        monitorId: Number.isInteger(monitorId) ? monitorId : null,
        bakedInVideo: !!bakedInVideo,
      };
      if (shape !== undefined) payload.shape = shape;
      emit('tailnet://host-cursor-state', payload);
    },
    setSessionSilent(sessionId, patch) {
      const sid = sessionId || P.get('sessionId');
      const sessions = readSessions();
      if (!sessions[sid]) return null;
      Object.assign(sessions[sid], patch || {});
      writeSessions(sessions);
      return project(sessions[sid]);
    },
    /* §11.2: 승인 요청을 이벤트 없이 만료/취소 (respond_approval → false 확인용) */
    expireApproval(requestId) { state.approvals = requestId ? state.approvals.filter((r) => r.requestId !== requestId) : []; },
    /* §11.2: 호스트 감독자가 리스너를 내림(일시 CLI 실패 등) → host-state-changed */
    simulateHostStop(recovery) { state.host.enabled = false; emit('tailnet://host-state-changed', JSON.parse(JSON.stringify({ ...hostDto(), recovery }))); },
    simulateNotReceiving(why) { notReceiving = why; toldHost(); },
    // Change the local Tailscale source, not a previously filtered answer. Refresh or emit explicitly.
    async simulateTailnet({ tagsByPeer, ...patch }) {
      Object.assign(state.tailnet, patch);
      if (tagsByPeer) for (const p of state.tailnet.peers) {
        if (!Object.hasOwn(tagsByPeer, p.peerId)) continue;
        const tags = tagsByPeer[p.peerId]; // [] = verified untagged; null = lookup failed
        p.tags = Array.isArray(tags) ? [...new Set(tags)].sort() : null;
      }
      await enforceTags(deviceData().host);
    },
    simulateVdd(reason) {
      return updateSession(P.get('sessionId'), {
        vddUnavailableReason: reason, canAddVirtualDisplay: !reason,
        canRemoveVirtualDisplay: !reason || reason === 'noFreeSlot',
      });
    },
    /* §11.3: displayState = ready | waitingDisplay | desktopHeld · desktop = default | winlogon | secure · uipiBlocked */
    simulateDesktop(sessionId, displayState, o) {
      const sid = sessionId || P.get('sessionId');
      const info = getSession(sid); if (!info) return null;
      const x = o || {};
      const desktop = x.desktop || (displayState === 'desktopHeld' ? 'secure' : 'default');
      // 보안 화면(UAC · 잠금 · 화면 보호기)으로 넘어가면 호스트가 화면 가리기를 스스로 해제 (계약 §3 Feature 2 해제 트리거 2)
      if (info.hostCurtainActive && (displayState !== 'ready' || desktop !== 'default')) emitCurtain(updateSession(sid, { hostCurtainActive: false }), 'secureDesktop');
      const next = updateSession(sid, { displayState, activeDesktop: desktop, uipiBlocked: !!x.uipiBlocked, epoch: (info.epoch || 1) + 1 });
      emit('tailnet://desktop-state', { sessionId: sid, desktop: next.activeDesktop, displayState, controllable: x.controllable !== false && displayState === 'ready' && !next.viewOnly && !x.uipiBlocked, uipiBlocked: !!x.uipiBlocked, epoch: next.epoch });
      if (displayState === 'ready') screensOf(sid).forEach((s) => { s.forceKey = true; notifyFrame(s); });
      return next;
    },
    simulateCopiedFiles,
    simulateClipboard(direction, kind, sessionId, seq) {
      const sid = sessionId || P.get('sessionId');
      emitTransfer(kind === 'image' ? { sessionId: sid, direction: direction || 'receive', kind: 'image', bytes: 182344, width: 1280, height: 720 } : { sessionId: sid, direction: direction || 'receive', kind: 'text', bytes: 38, preview: '2026-12 보고서 최종본.xlsx' }, seq);
    },
    // 호스트(수신) 파일: 상대 PC 가 이 PC 로 파일을 보냄 → 런처 수신 칩
    simulateReceive(fileName, error = null, state = 'failed') {
      const name = fileName || '회의자료.pdf';
      const t = { transferId: 'rx-' + (tSeq++), sessionId: hostSess ? hostSess.sessionId : 'host-sim', isHost: true, direction: 'receive', fileName: name, bytesSent: 0, totalBytes: 24 * 1024 * 1024, bytesPerSec: 0, state: 'transferring', savedName: null, error: null };
      if (error) {
        emitProgress({ ...t, state, error });
        return t.transferId;
      }
      transfers.set(t.transferId, Object.assign({ fail: /fail/i.test(name) }, t));
      setTimeout(() => fileTick(t.transferId), 120);
      return t.transferId;
    },
    // 수신 세션 시작 · 갱신: 상대 PC 가 이 PC 를 제어(발신 행 · 4대 상한에 섞이면 안 됨)
    // opts: { viewOnly, privacyPaused, hostCurtainActive, state: 'connected' | 'reconnecting' | 'disconnected', legacy(isHost 없는 구버전 DTO) }
    // 같은 PC 의 수신 세션이 이미 있으면 그 세션을 제자리에서 갱신(재연결 유예 · 보기 전용 전환 등)
    simulateHost(peerId, opts) {
      const o = opts || {};
      const p = state.tailnet.peers.find((x) => x.peerId === (peerId || 'pL3x9ACNTRL'));
      if (!p) return null;
      const same = hostSess && hostSess.peerId === p.peerId ? hostSess : null;
      const { host } = deviceData();
      if (!same) {
        const policy = effectiveInbound(host, p.peerId);
        if (!p.online || policy === 'blocked' || (policy === 'alwaysApprove' && o.auth && o.auth !== 'approval')) return null;
      }
      const viewOnly = host.peerRules.some(rule => currentRule(rule, p.peerId) && rule.viewOnlyOnly);
      if (!same || o.auth) hostAuth = o.auth || 'approval';
      const next = Object.assign(same || {
        sessionId: 'host-' + (tSeq++), peerId: p.peerId, peerName: p.hostName, peerIp: p.tailscaleIp, monitors: [], activeMonitorId: 0, openMonitorIds: [], capabilities: [],
        isHost: true, privacyPaused: false, hostCurtainActive: false, canHostCurtain: state.host.allowHostCurtain === true, hostCurtainReason: null,
      }, {
        state: o.state || 'connected', viewOnly: viewOnly || (o.viewOnly != null ? !!o.viewOnly : !!same?.viewOnly),
        reconnectAttempt: o.state === 'reconnecting' ? 1 : 0, reconnectMax: o.state === 'reconnecting' ? 26 : 0,
      });
      if (o.privacyPaused && !next.privacyPaused) numberPause(next);
      if (o.privacyPaused != null) next.privacyPaused = !!o.privacyPaused;
      if (o.hostCurtainActive != null) next.hostCurtainActive = !!o.hostCurtainActive && !next.privacyPaused && !next.viewOnly;
      if (o.legacy) delete next.isHost;
      hostSess = next.state === 'disconnected' ? null : next;
      emit('tailnet://session-state', Object.assign({}, next));
      return next.sessionId;
    },
    /* 서비스가 답하지 않아 연결 상태를 모름. 세션이 없으면 원격 허용이 켜져 있었을 때만 '누가 연결되어 있을 수 있음' */
    // The service stops, and the page did not hear of it yet.
    stopService() { Object.assign(state.service, { runningAsSystem: false, serviceRuns: false }); },
    simulateUnchecked(on, host = {}) {
      Object.assign(state.host, host, { connectionUnchecked: !!on, maybeConnected: !!on && !hostSess && !!state.host.enabled });
      emit('tailnet://host-state-changed', JSON.parse(JSON.stringify(hostDto())));
    },
    /* 계약 §3 Feature 3 — 호스트가 '화면 가리기'(런처 · 트레이 · Ctrl+Alt+Shift+P)를 누름.
     * sessionId 가 이 PC 의 수신 세션이면 호스트 쪽 상태를, 뷰어 세션이면 그 뷰어가 받는 통보를 흉내 냅니다. */
    simulateHostPrivacy(sessionId, paused) {
      const on = !!paused;
      if (hostSess && (!sessionId || sessionId === hostSess.sessionId) && !P.has('sessionId')) return setHostPrivacy(on) && Object.assign({}, hostSess);
      const sid = sessionId || P.get('sessionId');
      const info = getSession(sid); if (!info) return null;
      if (!!info.privacyPaused === on) return info;
      if (on) dropPending(sid, TD.mock.revertCode || 'privacyPaused');
      const now = getSession(sid);
      const epoch = (now.privacyEpoch || 0) + 1;
      if (on && now.hostCurtainActive) emitCurtain(updateSession(sid, { hostCurtainActive: false }), 'privacyPaused');
      const next = updateSession(sid, { privacyPaused: on, privacyEpoch: epoch });
      emit('tailnet://host-privacy-changed', { sessionId: sid, paused: on, epoch });
      if (!on) screensOf(sid).forEach((s) => { s.forceKey = true; notifyFrame(s); });
      return next;
    },
    /* 계약 §3 Feature 2 — 호스트 쪽 사정으로 가리기가 바뀜. reason: localEscape · secureDesktop · privacyPaused · unsupportedOs · disabledByHost · viewOnly · applyFailed */
    simulateHostCurtain(sessionId, active, reason) {
      const on = !!active;
      if (hostSess && (!sessionId || sessionId === hostSess.sessionId) && !P.has('sessionId')) {
        Object.assign(hostSess, { hostCurtainActive: on, hostCurtainReason: on ? null : reason || null });
        emit('tailnet://session-state', Object.assign({}, hostSess));
        return Object.assign({}, hostSess);
      }
      const sid = sessionId || P.get('sessionId');
      const info = getSession(sid); if (!info) return null;
      const blocked = reason === 'disabledByHost' || reason === 'unsupportedOs';
      const next = updateSession(sid, { hostCurtainActive: on, canHostCurtain: blocked ? false : on ? true : !!info.canHostCurtain, hostCurtainReason: blocked ? reason : null });
      emitCurtain(next, on ? null : reason);
      return next;
    },
    simulateTofu() { emit('tailnet://tofu-mismatch', { peerId: 'nT7kQ2CNTRL', peerName: 'OFFICE-DESKTOP', peerIp: '100.101.24.17', expectedFingerprint: '4C:9E:21:B7:0D:5A:E3:11:6F:A0:28:D4:91:0C:7B:E2:44:5A:D8:16:2B:90:4E:11:C7:AF:63:D0:C4:5D:E8:20', actualFingerprint: 'A1:07:5F:C2:9B:33:E8:40:12:DD:7A:6C:F0:58:21:9E:B4:0A:73:C9:5E:16:8F:E2:3D:A7:41:BC:09:6E:F2:D5' }); },
    unregisterWindow(sessionId) {
      const r = regOf(readWins(), sessionId), me = myLabel(sessionId);
      // Storage notifies the other windows. A local refresh would re-register the closing one.
      if (me) { delete r.wins[me]; saveReg(sessionId, r, false); }
    },
    recover() { state.recovered = true; state.tailnet.running = true; state.tailnet.warning = null; state.tailnet.peers.forEach((p) => { delete p.stale; }); },
    _encodeFrame: encodeFrame,
  };
})();

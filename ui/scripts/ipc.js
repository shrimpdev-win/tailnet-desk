/* Tauri 2 IPC 어댑터 — CONTRACTS §7.1 + §8.6 의 20개 커맨드 / §7.3 의 6개 이벤트 + §9.4 v1.2 확장(커맨드 10 · 이벤트 3) + §10 v0.3(커맨드 7 · 이벤트 2)
 * + §11 v0.4(커맨드 11 · 이벤트 3: 연결 단계 · 승인 재동기화 · VDD · 수신 폴더 · 파일 선택 · 전송 목록 · 별칭 · 자석 모드).
 * Native builds always use the Tauri bridge. */
(function () {
  'use strict';
  const TD = window.TD;
  const T = window.__TAURI_INTERNALS__;
  const isTauri = !!(T && typeof T.invoke === 'function');

  const COMMANDS = Object.freeze([
    'get_app_state', 'refresh_peers', 'ping_peer', 'set_host_enabled', 'set_unattended_pin', 'respond_approval',
    'get_device_access', 'set_remember_policy', 'revoke_remembered_device', 'remember_device', 'forget_device',
    'connect_peer', 'disconnect_session', 'send_session_control', 'send_session_input', 'sync_clipboard',
    'get_service_status', 'get_virtual_display_status',
    'open_viewer_window', 'close_viewer_window', 'get_session_info', 'poll_viewer_frame', 'set_host_firewall',
    'get_ui_preferences', 'update_ui_preferences',
    // v1.2 (§9.4)
    'set_session_monitors', 'get_quick_actions', 'save_quick_actions', 'run_quick_action',
    'send_file_to_peer', 'cancel_file_transfer', 'open_downloads_folder',
    'trust_peer_fingerprint', 'revoke_peer_fingerprint',
    // v0.3 (§10)
    'clipboard_push', 'clipboard_pull', 'set_clipboard_sync', 'set_window_monitors', 'window_move', 'update_viewer_toolbar',
    'open_transfer_folder', 'copy_transfer_path', 'reveal_remote_transfer',
    // v0.4 (§11)
    'cancel_connect', 'get_pending_approvals', 'install_virtual_display', 'add_virtual_monitor', 'remove_virtual_monitor',
    'pick_file_receive_dir', 'set_file_receive_dir', 'pick_and_send_files', 'request_host_file', 'list_session_transfers', 'viewer_inbox', 'open_viewer_inbox', 'set_peer_alias', 'set_magnetic_snap',
    'set_auto_start', 'set_toolbar_click_only', 'set_allow_uac_control',
    // v1.1.0: 호스트 라이브 세션 · 화면 가리기(호스트/클라이언트) · 원격 해상도
    'disconnect_host_session', 'set_host_privacy_paused', 'set_allow_host_curtain',
    'list_remote_display_modes', 'set_remote_display_mode', 'confirm_remote_display_mode', 'revert_remote_display_mode',
    'set_remote_host_curtain',
    // v1.1.0 polish: 런처 목록에서 PC 숨기기 (main 전용)
    'set_peer_hidden', 'set_hidden_peers',
  ]);
  const EVENTS = Object.freeze({
    peersUpdated: 'tailnet://peers-updated',
    approvalRequested: 'tailnet://approval-requested',
    sessionState: 'tailnet://session-state',
    quickActionsChanged: 'tailnet://quick-actions-changed',
    frameReady: 'tailnet://frame-ready',
    clipboardReceived: 'tailnet://clipboard-received',
    serviceAlert: 'tailnet://service-alert',
    // v1.2 (§9.4)
    fileProgress: 'tailnet://file-progress',
    fileTransferUpdated: 'tailnet://file-transfer-updated',
    tofuMismatch: 'tailnet://tofu-mismatch',
    activeMonitors: 'tailnet://active-monitors',
    // v0.3 (§10)
    clipboardTransferred: 'tailnet://clipboard-transferred',
    clipboardSyncChanged: 'tailnet://clipboard-sync-changed',
    uiPreferencesChanged: 'tailnet://ui-preferences-changed',
    // v0.4 (§11)
    hostStateChanged: 'tailnet://host-state-changed',
    connectStage: 'tailnet://connect-stage',
    desktopState: 'tailnet://desktop-state',
    // v1.1.0
    displayModeChanged: 'tailnet://display-mode-changed',
    hostCurtainChanged: 'tailnet://host-curtain-changed',
    hostPrivacyChanged: 'tailnet://host-privacy-changed',
  });
  const EVENT_NAMES = new Set(Object.values(EVENTS));
  // Rust emits these once per window (emit_to). An Any listener would also receive every other window's copy.
  const WINDOW_EVENTS = new Set([
    EVENTS.fileProgress, EVENTS.fileTransferUpdated, EVENTS.frameReady, EVENTS.sessionState,
    EVENTS.desktopState, EVENTS.activeMonitors, EVENTS.displayModeChanged, EVENTS.hostCurtainChanged,
    EVENTS.hostPrivacyChanged,
  ]);

  function invoke(cmd, args) {
    if (!COMMANDS.includes(cmd)) return Promise.reject(new Error('unknown command: ' + cmd));
    if (isTauri) return T.invoke(cmd, args || {});
    return TD.mock.invoke(cmd, args || {});
  }

  async function listen(event, cb) {
    if (!EVENT_NAMES.has(event)) throw new Error('unknown event: ' + event);
    if (!isTauri) return TD.mock.listen(event, cb);
    const target = WINDOW_EVENTS.has(event) ? { kind: 'WebviewWindow', label } : { kind: 'Any' };
    const G = window.__TAURI__;
    if (G && G.event && typeof G.event.listen === 'function') return G.event.listen(event, (e) => cb(e.payload), { target });
    const handler = T.transformCallback((e) => cb(e.payload));
    const eventId = await T.invoke('plugin:event|listen', { event, target, handler });
    return () => T.invoke('plugin:event|unlisten', { event, eventId });
  }

  const monId = (v) => (Number.isInteger(v) && v >= 0 ? v : null);
  const rawErr = (e) => (typeof e === 'string' ? e : (e && e.message) || '');
  /* [td:<code>] <detail> 접두사 · 알려진 영문 Rust 문구 → 현재 언어 문장 (TD.i18n.err) */
  const REVEAL_ERRORS = {
    'Too many folder open requests': '폴더 열기 요청이 너무 많습니다 · 잠시 후 다시 시도하세요',
    'Remote folder open already pending': '폴더 열기 요청이 너무 많습니다 · 잠시 후 다시 시도하세요',
    'Remote folder open timed out': '원격 PC가 폴더 열기에 응답하지 않습니다 · 다시 시도하세요',
    'Remote folder reveal requires host update': '상대 PC의 앱을 업데이트하세요',
    'Unknown transfer': '전송 기록을 찾을 수 없습니다 · 파일이 옮겨졌거나 삭제되었습니다',
  };
  const errText = (e, fallback) => {
    if (!TD.i18n) return fallback || rawErr(e) || '알 수 없는 오류';
    const known = REVEAL_ERRORS[rawErr(e)];
    return known ? TD.i18n.t(known) : TD.i18n.err(e, fallback);
  };

  function currentWindowLabel() {
    if (!isTauri) return 'main';
    const meta = T.metadata;
    const lbl = (meta && meta.currentWindow && meta.currentWindow.label)
      || (meta && meta.currentWebview && meta.currentWebview.label);
    if (!lbl) console.warn('[ipc] currentWindow.label unavailable; falling back to "main"');
    return lbl || 'main';
  }
  const label = currentWindowLabel();

  /* Tauri 2 네이티브 파일 드래그(tauri://drag-enter|over|drop|leave) — 실제 로컬 경로를 주는 유일한 경로.
   * 미리보기에서는 null 을 돌려주고 호출부가 DOM dragover/drop 으로 폴백합니다. */
  async function onDragDrop(cb) {
    if (!isTauri) return null;
    const targetLabel = currentWindowLabel();
    const names = ['tauri://drag-enter', 'tauri://drag-over', 'tauri://drag-drop', 'tauri://drag-leave'];
    const offs = [];
    const failed = [];
    for (const name of names) {
      const kind = name.slice('tauri://drag-'.length);
      const handler = T.transformCallback((e) => cb(Object.assign({ type: kind }, e.payload || {})));
      try {
        const eventId = await T.invoke('plugin:event|listen', { event: name, target: { kind: 'WebviewWindow', label: targetLabel }, handler });
        offs.push(() => T.invoke('plugin:event|unlisten', { event: name, eventId }).catch(() => {}));
      } catch (e) {
        console.warn('[ipc] native drag-drop listen failed:', name, targetLabel, e);
        failed.push({ event: name, error: e });
      }
    }
    if (!offs.length || failed.some((f) => f.event === 'tauri://drag-drop')) {
      offs.forEach((f) => f());
      const err = new Error('Native drag-drop listen failed: ' + failed.map((f) => f.event).join(', '));
      err.causes = failed;
      throw err;
    }
    return () => offs.forEach((f) => f());
  }

  /* 현재 창 제어(Tauri window 플러그인, 미리보기에서는 DOM API 폴백) */
  const win = {
    label,
    async setTitle(title) {
      document.title = title;
      if (isTauri) { try { await T.invoke('plugin:window|set_title', { label, value: title }); } catch (e) { /* 권한 없음: 문서 제목만 */ } }
    },
    async isFullscreen() {
      if (isTauri) { try { return await T.invoke('plugin:window|is_fullscreen', { label }); } catch (e) { /* 폴백 */ } }
      return !!document.fullscreenElement;
    },
    async setFullscreen(on) {
      if (isTauri) { try { await T.invoke('plugin:window|set_fullscreen', { label, value: on }); return; } catch (e) { /* 폴백 */ } }
      try { if (on) await document.documentElement.requestFullscreen(); else if (document.fullscreenElement) await document.exitFullscreen(); } catch (e) { /* 사용자 제스처 필요 */ }
    },
    async focus() {
      if (isTauri) { try { await T.invoke('plugin:window|set_focus', { label }); return; } catch (e) { /* 폴백 */ } }
      window.focus();
    },
    async close() {
      if (isTauri) { try { await T.invoke('plugin:window|close', { label }); return; } catch (e) { /* 폴백 */ } }
      window.close();
    },
    /* 프레임리스 런처 창 제어 (capabilities/windows.json · launcher-chrome.json) — 브라우저 미리보기에서는 숨김 */
    async minimize() { if (isTauri) await T.invoke('plugin:window|minimize', { label }); },
    async toggleMaximize() { if (isTauri) await T.invoke('plugin:window|toggle_maximize', { label }); },
    async isMaximized() { return isTauri ? !!(await T.invoke('plugin:window|is_maximized', { label })) : false; },
    async onResized(cb) {
      if (!isTauri) return null;
      const handler = T.transformCallback(() => cb());
      const eventId = await T.invoke('plugin:event|listen', { event: 'tauri://resize', target: { kind: 'Window', label }, handler });
      return () => T.invoke('plugin:event|unlisten', { event: 'tauri://resize', eventId }).catch(() => {});
    },
  };

  const api = {
    getAppState: () => invoke('get_app_state'),
    refreshPeers: () => invoke('refresh_peers'),
    pingPeer: (peerIp) => invoke('ping_peer', { peerIp }),
    setHostEnabled: (enabled) => invoke('set_host_enabled', { enabled }),
    setUnattendedPin: (enabled, pin) => invoke('set_unattended_pin', { enabled, pin: pin == null ? null : pin }),
    respondApproval: (requestId, allow, remember = false) => invoke('respond_approval', { requestId, allow, remember }),
    getDeviceAccess: (sessionId) => invoke('get_device_access', { sessionId }),
    setRememberPolicy: (enabled) => invoke('set_remember_policy', { enabled }),
    revokeRememberedDevice: (id) => invoke('revoke_remembered_device', { id }),
    rememberDevice: (sessionId, remember) => invoke('remember_device', { sessionId, remember }),
    forgetDevice: (id) => invoke('forget_device', { id }),
    connectPeer: (request) => invoke('connect_peer', { request }),
    disconnectSession: (sessionId) => invoke('disconnect_session', { sessionId }),
    sendSessionControl: (sessionId, command) => invoke('send_session_control', { sessionId, command }),
    sendSessionInput: (sessionId, event, follow = null) => invoke('send_session_input', { sessionId, event, follow }),
    syncClipboard: (sessionId, text) => invoke('sync_clipboard', { sessionId, text }),
    getServiceStatus: () => invoke('get_service_status'),
    getVirtualDisplayStatus: () => invoke('get_virtual_display_status'),
    // monitorId 는 Option<u32>: 생략(null)이면 백엔드가 대표/유일 창으로 추론 (0 도 유효한 ID)
    // monitorIds(1~4개)를 주면 스플릿 창 (§10.5) — 창 레이블 viewer-<sessionId>-w<n>
    openViewerWindow: (sessionId, monitorId, monitorIds) => invoke('open_viewer_window', { sessionId, monitorId: monId(monitorId), monitorIds: Array.isArray(monitorIds) && monitorIds.length ? monitorIds.map(monId).filter((x) => x != null) : null }),
    setWindowMonitors: (sessionId, monitorIds, expected) => invoke('set_window_monitors', { sessionId, monitorIds: monitorIds.map(monId).filter((x) => x != null), expected }),
    closeViewerWindow: (sessionId, monitorId) => invoke('close_viewer_window', { sessionId, monitorId: monId(monitorId) }),
    getSessionInfo: (sessionId, monitorId) => invoke('get_session_info', { sessionId, monitorId: monId(monitorId) }),
    pollViewerFrame: (sessionId, monitorId) => invoke('poll_viewer_frame', { sessionId, monitorId: monId(monitorId) }),
    setSessionMonitors: (sessionId, monitorIds) => invoke('set_session_monitors', { sessionId, monitorIds }),
    getQuickActions: (peerId) => invoke('get_quick_actions', { peerId }),
    saveQuickActions: (peerId, config, expected) => invoke('save_quick_actions', { peerId, config, expected }),
    runQuickAction: (sessionId, actionId) => invoke('run_quick_action', { sessionId, actionId }),
    sendFileToPeer: (sessionId, localPath) => invoke('send_file_to_peer', { sessionId, localPath }),
    cancelFileTransfer: (transferId) => invoke('cancel_file_transfer', { transferId }),
    openDownloadsFolder: () => invoke('open_downloads_folder'),
    trustPeerFingerprint: (peerId, fingerprintSha256) => invoke('trust_peer_fingerprint', { peerId, fingerprintSha256 }),
    revokePeerFingerprint: (peerId) => invoke('revoke_peer_fingerprint', { peerId }),
    setHostFirewall: (enabled) => invoke('set_host_firewall', { enabled }),
    getUiPreferences: () => invoke('get_ui_preferences'),
    updateUiPreferences: (prefs) => invoke('update_ui_preferences', { prefs }),
    // v0.3 (§10)
    clipboardPush: (sessionId) => invoke('clipboard_push', { sessionId }),
    clipboardPull: (sessionId) => invoke('clipboard_pull', { sessionId }),
    setClipboardSync: (sessionId, enabled) => invoke('set_clipboard_sync', { sessionId, enabled: !!enabled }),
    updateViewerToolbar: (hiddenToolbarItems) => invoke('update_viewer_toolbar', { hiddenToolbarItems }),
    openTransferFolder: (transferId) => invoke('open_transfer_folder', { transferId }),
    revealRemoteTransfer: (sessionId, transferId) => invoke('reveal_remote_transfer', { sessionId, transferId }),
    copyTransferPath: (transferId) => invoke('copy_transfer_path', { transferId }),
    // v0.4 (§11)
    cancelConnect: (peerId) => invoke('cancel_connect', { peerId }),
    getPendingApprovals: () => invoke('get_pending_approvals'),
    installVirtualDisplay: () => invoke('install_virtual_display'),
    // sessionId == null → 이 PC(main) 로컬 관리 · 문자열 → 뷰어가 원격 PC 에 요청
    addVirtualMonitor: (sessionId, width, height, refreshHz) => invoke('add_virtual_monitor', { sessionId: sessionId || null, width, height, refreshHz }),
    removeVirtualMonitor: (sessionId, monitorId) => invoke('remove_virtual_monitor', { sessionId: sessionId || null, monitorId }),
    pickFileReceiveDir: () => invoke('pick_file_receive_dir'),
    setFileReceiveDir: (dir) => invoke('set_file_receive_dir', { dir: dir == null ? null : dir }),
    pickAndSendFiles: (sessionId) => invoke('pick_and_send_files', { sessionId }),
    requestHostFile: (sessionId) => invoke('request_host_file', { sessionId }),
    viewerInbox: (sessionId) => invoke('viewer_inbox', { sessionId }),
    openViewerInbox: (sessionId) => invoke('open_viewer_inbox', { sessionId }),
    listSessionTransfers: (sessionId) => invoke('list_session_transfers', { sessionId }),
    setPeerAlias: (peerId, alias) => invoke('set_peer_alias', { peerId, alias: alias == null || alias === '' ? null : alias }),
    setMagneticSnap: (enabled) => invoke('set_magnetic_snap', { enabled: !!enabled }),
    setToolbarClickOnly: (enabled) => invoke('set_toolbar_click_only', { enabled: !!enabled }),
    setAutoStart: (enabled) => invoke('set_auto_start', { enabled }),
    setAllowUacControl: (enabled) => invoke('set_allow_uac_control', { enabled: !!enabled }),
    // v1.1.0 — 이 PC 로 들어온 수신 세션(main 전용)
    disconnectHostSession: () => invoke('disconnect_host_session'),
    setHostPrivacyPaused: (paused) => invoke('set_host_privacy_paused', { paused: !!paused }),
    setAllowHostCurtain: (enabled) => invoke('set_allow_host_curtain', { enabled: !!enabled }),
    // v1.1.0 — 뷰어 창(세션 소유 창) 전용
    listRemoteDisplayModes: (sessionId, monitorId) => invoke('list_remote_display_modes', { sessionId, monitorId }),
    setRemoteDisplayMode: (sessionId, monitorId, width, height, refreshHz) => invoke('set_remote_display_mode', { sessionId, monitorId, width, height, refreshHz }),
    confirmRemoteDisplayMode: (sessionId, monitorId, requestId) => invoke('confirm_remote_display_mode', { sessionId, monitorId, requestId }),
    revertRemoteDisplayMode: (sessionId, monitorId, requestId, restoreOriginal) => invoke('revert_remote_display_mode', { sessionId, monitorId, requestId, restoreOriginal: !!restoreOriginal }),
    setRemoteHostCurtain: (sessionId, enabled) => invoke('set_remote_host_curtain', { sessionId, enabled: !!enabled }),
    // v1.1.0 polish — 런처 목록에서 PC 숨기기 (main 전용 · 갱신된 UiPreferences 반환)
    setPeerHidden: (peerId, hidden) => invoke('set_peer_hidden', { peerId, hidden: !!hidden }),
    setHiddenPeers: (peerIds) => invoke('set_hidden_peers', { peerIds: Array.isArray(peerIds) ? peerIds : [] }),
  };

  /* R-05: WebCodecs H.264 디코드 가능 여부를 1회만 확인(1080p Level 4.0 기준 · HW → SW → no-preference 폴백) */
  let h264Probe = null;
  function detectH264() {
    if (!h264Probe) {
      h264Probe = (async () => {
        const VD = window.VideoDecoder;
        if (typeof VD !== 'function' || typeof VD.isConfigSupported !== 'function') return false;
        const profiles = [
          { codec: 'avc1.42E028', codedWidth: 1920, codedHeight: 1080 },
          { codec: 'avc1.42E01F', codedWidth: 1280, codedHeight: 720 },
        ];
        const accels = ['prefer-hardware', 'prefer-software', 'no-preference'];
        for (const profile of profiles) {
          for (const hardwareAcceleration of accels) {
            try {
              const r = await VD.isConfigSupported(Object.assign({ hardwareAcceleration, optimizeForLatency: true }, profile));
              if (r && r.supported) return true;
            } catch (e) { /* 다음 후보 */ }
          }
        }
        return false;
      })();
    }
    return h264Probe;
  }

  /* 테마 적용: "system" 은 prefers-color-scheme 를 실시간 추적 */
  const mq = window.matchMedia ? window.matchMedia('(prefers-color-scheme: dark)') : null;
  let themePref = document.documentElement.getAttribute('data-theme-pref') || 'system';
  function applyTheme(pref) {
    themePref = pref === 'light' || pref === 'dark' ? pref : 'system';
    const dark = themePref === 'dark' || (themePref === 'system' && mq && mq.matches);
    document.documentElement.setAttribute('data-theme', dark ? 'dark' : 'light');
    document.documentElement.setAttribute('data-theme-pref', themePref);
    try { localStorage.setItem('td.theme', themePref); } catch (e) { /* 무시 */ }
  }
  if (mq) mq.addEventListener('change', () => { if (themePref === 'system') applyTheme('system'); });

  TD.ipc = Object.assign(api, { invoke, listen, isTauri, COMMANDS, EVENTS, errText, rawErr, win, applyTheme, detectH264, onDragDrop });
})();

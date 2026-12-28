/* Tauri 2 IPC 어댑터 — CONTRACTS §7.1 + §8.6 의 20개 커맨드 / §7.3 의 6개 이벤트 + §9.4 v1.2 확장(커맨드 10 · 이벤트 3) + §10 v0.3(커맨드 7 · 이벤트 2)
 * + §11 v0.4(커맨드 11 · 이벤트 3: 연결 단계 · 승인 재동기화 · VDD · 수신 폴더 · 파일 선택 · 전송 목록 · 별칭 · 자석 모드).
 * Native builds always use the Tauri bridge. */
(function () {
  'use strict';
  const TD = window.TD;
  const T = window.__TAURI_INTERNALS__;
  const isTauri = !!(T && typeof T.invoke === 'function');

  // PeerTagPolicy on the wire. The registry includes inactive entries; a pause
  // never mutates that registry. Older services omit the optional fields.
  const tagFields = new Set(['network', 'dnsSuffix', 'tags', 'blockedTags', 'inactiveTags', 'disabled']);
  const noTags = Object.freeze([]);
  const unrestricted = Object.freeze({ tags: noTags, blockedTags: noTags });
  const validTag = (tag) => typeof tag === 'string' && /^tag:[a-z][a-z0-9-]{0,62}$/.test(tag);
  function validTagPolicy(policy) {
    if (!policy || !Array.isArray(policy.tags)) return false;
    for (const key in policy) if (!tagFields.has(key)) return false;
    const { network, dnsSuffix, tags, blockedTags = noTags, inactiveTags = noTags, disabled = false } = policy;
    if (!Array.isArray(blockedTags) || !Array.isArray(inactiveTags) || typeof disabled !== 'boolean') return false;
    const total = tags.length + blockedTags.length;
    if (!total) return network === '' && dnsSuffix === '' && !disabled && !inactiveTags.length;
    if (total > 32 || inactiveTags.length > total ||
        typeof network !== 'string' || !network || network.trim() !== network || /[\u0000-\u001f\u007f-\u009f]/.test(network) ||
        network.length > 256 || (/[^\x00-\x7f]/.test(network) && new TextEncoder().encode(network).length > 256) ||
        typeof dnsSuffix !== 'string' || dnsSuffix.length > 253 ||
        !dnsSuffix.split('.').every(label => /^[a-z0-9-]{1,63}$/.test(label) && !label.startsWith('-') && !label.endsWith('-'))) return false;
    const registry = new Set(tags);
    for (const tag of blockedTags) registry.add(tag);
    if (registry.size !== total || !tags.every(validTag) || !blockedTags.every(validTag)) return false;
    // Deleting from the temporary set rejects both unregistered and repeated names.
    return inactiveTags.every(tag => registry.delete(tag));
  }
  const restricted = (p) => !!p && !p.disabled && p.tags.length + (p.blockedTags?.length || 0) > (p.inactiveTags?.length || 0);
  function effective(policy) {
    if (!restricted(policy)) return unrestricted;
    const { tags, blockedTags = noTags, inactiveTags } = policy;
    if (!inactiveTags?.length) return { tags, blockedTags };
    const active = tag => !inactiveTags.includes(tag);
    return { tags: tags.filter(active), blockedTags: blockedTags.filter(active) };
  }
  const sameNames = (a = noTags, b = noTags) => a.length === b.length && a.every(tag => b.includes(tag));
  const sameRules = (a, b) => a === b || (!!a && !!b && a.network === b.network && a.dnsSuffix === b.dnsSuffix
    && !!a.disabled === !!b.disabled && sameNames(a.tags, b.tags) && sameNames(a.blockedTags, b.blockedTags)
    && sameNames(a.inactiveTags, b.inactiveTags));
  const matches = ({ tags, blockedTags }, peerTags = noTags) => Array.isArray(peerTags)
    && !blockedTags.some(tag => peerTags.includes(tag)) && (!tags.length || tags.some(tag => peerTags.includes(tag)));
  TD.peerTags = Object.freeze({ valid: validTagPolicy, validTag, restricted, effective, sameRules, matches });

  const COMMANDS = Object.freeze([
    'get_app_state', 'refresh_peers', 'ping_peer', 'set_host_enabled', 'set_unattended_pin', 'respond_approval',
    'get_device_access', 'set_remember_policy', 'revoke_remembered_device', 'remember_device', 'forget_device',
    'connect_peer', 'disconnect_session', 'send_session_control', 'send_session_input',
    'set_viewer_drag_regions', 'send_viewer_drag',
    'get_service_status', 'get_virtual_display_status',
    'open_viewer_window', 'close_viewer_window', 'get_session_info', 'get_viewer_metrics', 'poll_viewer_frame', 'set_host_firewall',
    'get_ui_preferences', 'update_ui_preferences', 'set_host_option',
    // v1.2 (§9.4)
    'set_session_monitors', 'get_quick_actions', 'save_quick_actions', 'run_quick_action',
    'send_file_to_peer', 'cancel_file_transfer', 'open_downloads_folder',
    'prepare_copied_files', 'send_copied_files', 'discard_copied_files',
    'trust_peer_fingerprint', 'revoke_peer_fingerprint',
    // v0.3 (§10)
    'copy_text', 'clipboard_push', 'clipboard_pull', 'clipboard_sync_for_paste', 'set_clipboard_sync', 'set_window_monitors', 'window_move', 'update_viewer_toolbar',
    'open_transfer_folder', 'copy_transfer_path', 'reveal_remote_transfer', 'acknowledge_service_receipt',
    'copy_remote_transfer_path', 'drop_remote_transfer', 'drag_transfer_out',
    // v0.4 (§11)
    'cancel_connect', 'get_pending_approvals', 'install_virtual_display', 'add_virtual_monitor', 'remove_virtual_monitor',
    'pick_file_receive_dir', 'set_file_receive_dir', 'pick_and_send_files', 'request_host_file', 'list_session_transfers', 'viewer_inbox', 'open_viewer_inbox', 'set_peer_alias', 'set_magnetic_snap',
    'set_auto_start', 'set_toolbar_click_only', 'set_monitor_bar_collapsed', 'set_auto_copy_sent_file_path', 'set_allow_uac_control',
    // v1.1.0: 호스트 라이브 세션 · 화면 가리기(호스트/클라이언트) · 원격 해상도
    'disconnect_host_session', 'set_host_privacy_paused', 'set_allow_host_curtain',
    'list_remote_display_modes', 'set_remote_display_mode', 'confirm_remote_display_mode', 'revert_remote_display_mode',
    'set_remote_host_curtain',
    // v1.1.0 polish: 런처 목록에서 PC 숨기기 (main 전용)
    'set_peer_hidden', 'set_hidden_peers',
    // PC별 접근 제어: 발신 연결 잠금 · 수신 정책 (main 전용)
    'set_peer_locked', 'set_peer_inbound_policy', 'set_default_inbound_policy', 'set_peer_tag_policy',
    // v1.2 Plan A: 비디오 코덱 선호 · 폴백 피드백 (videoHevc 협상 세션 전용) · 호스트 HEVC 허용(main 전용)
    'set_video_codec', 'report_video_codec_fallback', 'set_allow_hevc',
    // v1.2 ②: 재부팅 후 로그인 전 원격 접속 · Tailscale Unattended (main 전용)
    'get_pre_login_status', 'set_pre_login_access', 'enable_tailscale_unattended',
    // v1.2 수동 업데이트 확인 (main 전용 · 설정 → 정보 클릭 시 1회)
    'check_for_update', 'open_update_download_page',
    // v1.3 Wave 2 동결 계약 (17개 커맨드)
    'set_auto_lock_on_disconnect', 'set_host_disarm_at', 'set_allow_ghost_pointer', 'set_peer_view_only',
    'get_security_log', 'clear_security_log', 'get_diag_summary', 'export_diag_summary_txt',
    'get_totp_status', 'start_totp_setup', 'confirm_totp_setup', 'set_unattended_auth_mode', 'disable_totp',
    'issue_one_time_code', 'list_one_time_codes', 'revoke_one_time_code', 'send_pointer_ping',
    // v1.3.x 설정 접근 보호 (설정 잠금 + 원격 연결 중 설정 변경 + 관리자 복구)
    'get_settings_access', 'get_settings_protection', 'set_settings_protection',
    'unlock_settings', 'lock_settings', 'recover_settings_protection',
  ]);
  const EVENTS = Object.freeze({
    peersUpdated: 'tailnet://peers-updated',
    approvalRequested: 'tailnet://approval-requested',
    sessionState: 'tailnet://session-state',
    deviceRemembered: 'tailnet://device-remembered',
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
    // v1.2 live cursor baking state
    hostCursorState: 'tailnet://host-cursor-state',
  });
  const COMMAND_SET = new Set(COMMANDS);
  const EVENT_NAMES = new Set(Object.values(EVENTS));
  // Rust emits these once per window (emit_to). An Any listener would also receive every other window's copy.
  const WINDOW_EVENTS = new Set([
    EVENTS.fileProgress, EVENTS.fileTransferUpdated, EVENTS.frameReady, EVENTS.sessionState,
    EVENTS.desktopState, EVENTS.activeMonitors, EVENTS.displayModeChanged, EVENTS.hostCurtainChanged,
    EVENTS.hostPrivacyChanged, EVENTS.hostCursorState, EVENTS.deviceRemembered,
  ]);

  function invoke(cmd, args) {
    if (!COMMAND_SET.has(cmd)) return Promise.reject(new Error('unknown command: ' + cmd));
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

  const camelAuthMode = (m) => {
    const k = String(m || '').replace(/[\s_-]+/g, '').toLowerCase();
    if (k === 'totponly' || k === 'otponly') return 'totpOnly';
    if (k === 'pinandtotp' || k === 'pinandotp' || k === 'pin+otp') return 'pinAndTotp';
    if (k === 'pinonly') return 'pinOnly';
    return null;
  };
  // 모르는 방식을 다른 방식으로 바꿔 보내지 않음
  const withAuthMode = (m, send) => {
    const mode = camelAuthMode(m);
    return mode ? send(mode) : Promise.reject(new Error('모르는 인증 방식이라 바꾸지 않았습니다 · 인증 방식을 다시 고르거나 앱을 업데이트하세요'));
  };
  // The app compares whose settings the page showed, those of the service (true) or its own (false), with whoever answers by now.
  const toHost = (cmd, args, fromService) => (typeof fromService === 'boolean'
    ? invoke(cmd, { ...args, fromService })
    : Promise.reject(new Error('아직 확인하지 못했습니다 · 잠시 후 다시 시도하세요')));
  const clampNorm10k = (v) => Math.max(0, Math.min(10000, Math.round(v)));
  const rawErr = (e) => (typeof e === 'string' ? e : (e && e.message) || '');
  /* [td:<code>] <detail> 접두사 · 알려진 영문 Rust 문구 → 현재 언어 문장 (TD.i18n.err) */
  const COMMAND_ERRORS = {
    'Peer tag not allowed': '허용된 Tailscale 태그가 없는 PC입니다.',
    'Peer tag policy unavailable': '태그 제한 설정을 확인할 수 없습니다.',
    'Invalid peer tag policy': '태그 형식과 중복 여부를 확인하세요.',
    'Tailnet changed': '현재 테일넷을 다시 확인하세요.',
    'Too many folder open requests': '요청이 너무 많습니다 · 잠시 후 다시 시도하세요',
    'Remote folder open already pending': '폴더 열기 요청이 너무 많습니다 · 잠시 후 다시 시도하세요',
    'Remote folder open timed out': '원격 PC가 폴더 열기에 응답하지 않습니다 · 다시 시도하세요',
    'Remote folder reveal requires host update': '상대 PC의 앱을 업데이트하세요',
    'Remote transfer expired': '이전 연결에서 보낸 파일입니다 · 원격 작업을 하려면 다시 보내세요',
    'Unknown transfer': '전송 기록을 찾을 수 없습니다 · 파일이 옮겨졌거나 삭제되었습니다',
    'Received file no longer exists': '파일이 옮겨졌거나 삭제되었습니다',
    'Cannot copy the remote path': '경로를 복사하지 못했습니다 · 다시 시도하세요',
    'Nothing here accepts the file': '여기에는 파일을 놓을 수 없습니다',
    'Cannot drop the file': '파일을 놓지 못했습니다 · 다시 시도하세요',
    'Cannot drag the file': '파일을 놓지 못했습니다 · 다시 시도하세요',
    'Drag already active': '파일을 놓지 못했습니다 · 다시 시도하세요',
    'Remote file request already pending': '요청이 너무 많습니다 · 잠시 후 다시 시도하세요',
    'Remote file request timed out': '원격 PC가 응답하지 않습니다 · 다시 시도하세요',
    'Remote file request requires host update': '상대 PC의 앱을 업데이트하세요',
  };
  const errText = (e, fallback) => {
    if (!TD.i18n) return fallback || rawErr(e) || '알 수 없는 오류';
    const known = COMMAND_ERRORS[rawErr(e)];
    return known ? TD.i18n.t(known) : TD.i18n.err(e, fallback);
  };

  // By its code first: the message is meant for the log.
  const alertText = (a) => errText(a.code === 'serviceUnavailable' ? '[td:service.unavailable]' : a.message);

  // Ending a session that is already gone has done what was asked.
  const sessionGone = (e) => errText(e) === TD.t('세션이 종료되었습니다');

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
    /* 전환하지 못하면 거절 → 부르는 쪽이 실제 상태를 다시 읽어 표시 */
    async setFullscreen(on) {
      let failure = null;
      if (isTauri) { try { await T.invoke('plugin:window|set_fullscreen', { label, value: on }); return; } catch (e) { failure = e; /* 폴백 */ } }
      if (on) await document.documentElement.requestFullscreen();
      else if (document.fullscreenElement) await document.exitFullscreen();
      else if (failure) throw failure;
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
    async isVisible() { return isTauri ? !!(await T.invoke('plugin:window|is_visible', { label })) : true; },
    async isMinimized() { return isTauri ? !!(await T.invoke('plugin:window|is_minimized', { label })) : false; },
    async onResized(cb) {
      if (!isTauri) return () => {};
      const handler = T.transformCallback(() => cb());
      const eventId = await T.invoke('plugin:event|listen', { event: 'tauri://resize', target: { kind: 'Window', label }, handler });
      return () => T.invoke('plugin:event|unlisten', { event: 'tauri://resize', eventId }).catch(() => {});
    },
  };

  /* Values go to the app as they are. It refuses a wrong type, so a mistake here shows at once.
   * Only a value that may be left out becomes null. */
  const api = {
    getAppState: () => invoke('get_app_state'),
    refreshPeers: () => invoke('refresh_peers'),
    pingPeer: (peerIp) => invoke('ping_peer', { peerIp }),
    // `state` names what was on show when the user pressed. Switching on is refused if it is no longer so.
    setHostEnabled: (enabled, state) => invoke('set_host_enabled', { enabled, state }),
    // state = the name of the host state that was on show, only if the switch said that Windows will ask for an administrator
    setHostOption: (option, enabled, state) => invoke('set_host_option', { option, enabled, ...(state && { state }) }),
    setUnattendedPin: (enabled, pin) => invoke('set_unattended_pin', { enabled, pin: pin ?? null }),
    respondApproval: (requestId, allow, remember = false) => invoke('respond_approval', { requestId, allow, remember }),
    getDeviceAccess: (sessionId) => invoke('get_device_access', { sessionId }),
    setRememberPolicy: (enabled) => invoke('set_remember_policy', { enabled }),
    revokeRememberedDevice: (id) => invoke('revoke_remembered_device', { id }),
    // state: 'saved' until expiresAtUnix · 'pendingUnlock' = deviceRemembered on main tells the end · 'none'
    async rememberDevice(sessionId, remember) {
      const saved = await invoke('remember_device', { sessionId, remember });
      if (saved === 'pendingUnlock') return { state: saved, expiresAtUnix: null };
      return { state: saved == null ? 'none' : 'saved', expiresAtUnix: saved ?? null };
    },
    forgetDevice: (id) => invoke('forget_device', { id }),
    connectPeer: (request) => invoke('connect_peer', { request }),
    disconnectSession: (sessionId) => invoke('disconnect_session', { sessionId }),
    sendSessionControl: (sessionId, command) => invoke('send_session_control', { sessionId, command }),
    sendSessionInput: (sessionId, event, follow = null) => invoke('send_session_input', { sessionId, event, follow }),
    setViewerDragRegions: (sessionId, epoch, viewport, regions) => invoke('set_viewer_drag_regions', { sessionId, epoch, viewport, regions }),
    sendViewerDrag: (sessionId, x, y, discardEpoch = null) => invoke('send_viewer_drag', { sessionId, x, y, discardEpoch }),
    getServiceStatus: () => invoke('get_service_status'),
    getVirtualDisplayStatus: () => invoke('get_virtual_display_status'),
    // monitorId 는 Option<u32>: 생략(null)이면 백엔드가 대표/유일 창으로 추론 (0 도 유효한 ID)
    // monitorIds(1~4개)를 주면 스플릿 창 (§10.5) — 창 레이블 viewer-<sessionId>-w<n>
    openViewerWindow: (sessionId, monitorId, monitorIds) => invoke('open_viewer_window', { sessionId, monitorId: monitorId ?? null, monitorIds: monitorIds?.length ? monitorIds : null }),
    setWindowMonitors: (sessionId, monitorIds, expected) => invoke('set_window_monitors', { sessionId, monitorIds, expected }),
    // transfer = { kind: 'separate' | 'replace' | 'join', … } · 반환: 이 연결의 창들이 보여 주는 모니터
    transferWindowMonitors: (sessionId, monitorIds, transfer) => invoke('set_window_monitors', { sessionId, monitorIds, transfer }),
    moveWindow: (sessionId, operation) => invoke('window_move', { sessionId, operation }),
    closeViewerWindow: (sessionId, monitorId) => invoke('close_viewer_window', { sessionId, monitorId: monitorId ?? null }),
    getSessionInfo: (sessionId, monitorId) => invoke('get_session_info', { sessionId, monitorId: monitorId ?? null }),
    getViewerMetrics: (sessionId, monitorId) => invoke('get_viewer_metrics', { sessionId, monitorId: monitorId ?? null }),
    pollViewerFrame: (sessionId, monitorId) => invoke('poll_viewer_frame', { sessionId, monitorId }),
    setSessionMonitors: (sessionId, monitorIds) => invoke('set_session_monitors', { sessionId, monitorIds }),
    getQuickActions: (peerId) => invoke('get_quick_actions', { peerId }),
    saveQuickActions: (peerId, config, expected) => invoke('save_quick_actions', { peerId, config, expected }),
    runQuickAction: (sessionId, actionId) => invoke('run_quick_action', { sessionId, actionId }),
    sendFileToPeer: (sessionId, localPath) => invoke('send_file_to_peer', { sessionId, localPath }),
    prepareCopiedFiles: (sessionId) => invoke('prepare_copied_files', { sessionId }),
    sendCopiedFiles: (sessionId, ticket) => invoke('send_copied_files', { sessionId, ticket }),
    discardCopiedFiles: (sessionId, ticket) => invoke('discard_copied_files', { sessionId, ticket }),
    cancelFileTransfer: (transferId) => invoke('cancel_file_transfer', { transferId }),
    openDownloadsFolder: () => invoke('open_downloads_folder'),
    trustPeerFingerprint: (peerId, fingerprintSha256) => invoke('trust_peer_fingerprint', { peerId, fingerprintSha256 }),
    revokePeerFingerprint: (peerId) => invoke('revoke_peer_fingerprint', { peerId }),
    setHostFirewall: (enabled) => invoke('set_host_firewall', { enabled }),
    getUiPreferences: () => invoke('get_ui_preferences'),
    updateUiPreferences: (prefs) => invoke('update_ui_preferences', { prefs }),
    // v0.3 (§10)
    // Every copy of the launcher goes this way: navigator.clipboard reports success even when Windows refused the text.
    copyText: (text) => invoke('copy_text', { text }),
    clipboardPush: (sessionId) => invoke('clipboard_push', { sessionId }),
    clipboardPull: (sessionId) => invoke('clipboard_pull', { sessionId }),
    clipboardSyncForPaste: (sessionId) => invoke('clipboard_sync_for_paste', { sessionId }),
    setClipboardSync: (sessionId, enabled) => invoke('set_clipboard_sync', { sessionId, enabled }),
    updateViewerToolbar: (hiddenToolbarItems) => invoke('update_viewer_toolbar', { hiddenToolbarItems }),
    openTransferFolder: (transferId) => invoke('open_transfer_folder', { transferId }),
    acknowledgeServiceReceipt: (transferId) => invoke('acknowledge_service_receipt', { transferId }),
    revealRemoteTransfer: (sessionId, transferId) => invoke('reveal_remote_transfer', { sessionId, transferId }),
    copyTransferPath: (transferId) => invoke('copy_transfer_path', { transferId }),
    copyRemoteTransferPath: (sessionId, transferId) => invoke('copy_remote_transfer_path', { sessionId, transferId }),
    dropRemoteTransfer: (sessionId, transferId, monitorId, normX, normY) => invoke('drop_remote_transfer', { sessionId, transferId, monitorId, normX, normY }),
    dragTransferOut: (transferId) => invoke('drag_transfer_out', { transferId }),
    // v0.4 (§11)
    cancelConnect: (peerId) => invoke('cancel_connect', { peerId }),
    getPendingApprovals: () => invoke('get_pending_approvals'),
    installVirtualDisplay: () => invoke('install_virtual_display'),
    // sessionId == null → 이 PC(main) 로컬 관리 · 문자열 → 뷰어가 원격 PC 에 요청
    addVirtualMonitor: (sessionId, width, height, refreshHz) => invoke('add_virtual_monitor', { sessionId: sessionId || null, width, height, refreshHz }),
    removeVirtualMonitor: (sessionId, monitorId) => invoke('remove_virtual_monitor', { sessionId: sessionId || null, monitorId }),
    pickFileReceiveDir: () => invoke('pick_file_receive_dir'),
    setFileReceiveDir: (dir) => invoke('set_file_receive_dir', { dir: dir ?? null }),
    pickAndSendFiles: (sessionId) => invoke('pick_and_send_files', { sessionId }),
    requestHostFile: (sessionId) => invoke('request_host_file', { sessionId }),
    viewerInbox: (sessionId) => invoke('viewer_inbox', { sessionId }),
    openViewerInbox: (sessionId) => invoke('open_viewer_inbox', { sessionId }),
    listSessionTransfers: (sessionId) => invoke('list_session_transfers', { sessionId }),
    setPeerAlias: (peerId, alias) => invoke('set_peer_alias', { peerId, alias: alias == null || alias === '' ? null : alias }),
    setMagneticSnap: (enabled) => invoke('set_magnetic_snap', { enabled }),
    setToolbarClickOnly: (enabled) => invoke('set_toolbar_click_only', { enabled }),
    setMonitorBarCollapsed: (enabled) => invoke('set_monitor_bar_collapsed', { enabled }),
    setAutoCopySentFilePath: (enabled) => invoke('set_auto_copy_sent_file_path', { enabled }),
    setAutoStart: (enabled) => invoke('set_auto_start', { enabled }),
    setAllowUacControl: (enabled, state) => invoke('set_allow_uac_control', { enabled, ...(state && { state }) }),
    // v1.1.0 — 이 PC 로 들어온 수신 세션(main 전용)
    // sessionId = 끊으려던 세션. 다른 세션은 끊지 않으며, 끝난 것을 확인하지 못하면 오류가 됨
    disconnectHostSession: (sessionId) => invoke('disconnect_host_session', { sessionId }),
    // 다시 시작은 그 항목이 만들어진 세션에만 적용됨. 반환: 연결된 PC가 있는지
    // pause = the number of the pause that the item showed. The service resumes only that one; an older service has no numbers.
    setHostPrivacyPaused: (paused, sessionId, pause) => invoke('set_host_privacy_paused', {
      paused, sessionId: paused ? null : sessionId || null, pause: paused ? null : pause ?? null,
    }),
    setAllowHostCurtain: (enabled) => invoke('set_allow_host_curtain', { enabled }),
    // v1.1.0 — 뷰어 창(세션 소유 창) 전용
    listRemoteDisplayModes: (sessionId, monitorId) => invoke('list_remote_display_modes', { sessionId, monitorId }),
    setRemoteDisplayMode: (sessionId, monitorId, width, height, refreshHz) => invoke('set_remote_display_mode', { sessionId, monitorId, width, height, refreshHz }),
    confirmRemoteDisplayMode: (sessionId, monitorId, requestId) => invoke('confirm_remote_display_mode', { sessionId, monitorId, requestId }),
    revertRemoteDisplayMode: (sessionId, monitorId, requestId, restoreOriginal) => invoke('revert_remote_display_mode', { sessionId, monitorId, requestId, restoreOriginal }),
    setRemoteHostCurtain: (sessionId, enabled) => invoke('set_remote_host_curtain', { sessionId, enabled }),
    // v1.1.0 polish — 런처 목록에서 PC 숨기기 (main 전용 · 갱신된 UiPreferences 반환)
    setPeerHidden: (peerId, hidden) => invoke('set_peer_hidden', { peerId, hidden }),
    setHiddenPeers: (peerIds) => invoke('set_hidden_peers', { peerIds }),
    // PC별 접근 제어 (main 전용) — 잠금은 갱신된 UiPreferences, 수신 정책('default' | 'trusted' | 'alwaysApprove' | 'blocked')과
    // 기본 수신 정책('allowAll' | 'alwaysApprove' | 'allowlistOnly')은 갱신된 DeviceAccess 반환
    setPeerLocked: (peerId, locked) => invoke('set_peer_locked', { peerId, locked }),
    setPeerInboundPolicy: (peerId, policy) => invoke('set_peer_inbound_policy', { peerId, policy }),
    setDefaultInboundPolicy: (policy) => invoke('set_default_inbound_policy', { policy }),
    setPeerTagPolicy: (policy) => invoke('set_peer_tag_policy', { policy }),
    // v1.2 Plan A — 비디오 코덱 선택 · 디코더 폴백 피드백 (view-only 포함 허용) · 호스트 HEVC 런타임 스위치(main 전용)
    setAllowHevc: (enabled) => invoke('set_allow_hevc', { enabled }),
    // v1.2 ② — 재부팅 후 로그인 전 원격 접속 · Tailscale Unattended (main 전용)
    getPreLoginStatus: () => invoke('get_pre_login_status'),
    setPreLoginAccess: (enabled, state) => invoke('set_pre_login_access', { enabled, state }),
    enableTailscaleUnattended: () => invoke('enable_tailscale_unattended'),
    // v1.2 수동 업데이트 확인 (main 전용 · 설정 → 정보 직접 클릭 시 1회)
    checkForUpdate: (lang) => invoke('check_for_update', { lang: lang || null }),
    openUpdateDownloadPage: (lang) => invoke('open_update_download_page', { lang: lang || null }),
    setVideoCodec: (sessionId, preference) => invoke('set_video_codec', { sessionId, preference }),
    reportVideoCodecFallback: (sessionId, monitorId, failedCodec, reason, lastGoodSeq) => invoke('report_video_codec_fallback', {
      sessionId,
      monitorId,
      failedCodec,
      reason,
      lastGoodSeq,
    }),
    onHostCursorState: (cb) => listen(EVENTS.hostCursorState, cb),
    // v1.3 Wave 2 동결 계약 (17개 커맨드)
    setAutoLockOnDisconnect: (enabled) => invoke('set_auto_lock_on_disconnect', { enabled }),
    setHostDisarmAt: (disarmAtUnix) => invoke('set_host_disarm_at', { disarmAtUnix: disarmAtUnix ?? null }),
    setAllowGhostPointer: (enabled) => invoke('set_allow_ghost_pointer', { enabled }),
    setPeerViewOnly: (peerId, viewOnlyOnly) => invoke('set_peer_view_only', { peerId, viewOnlyOnly }),
    getSecurityLog: () => invoke('get_security_log'),
    clearSecurityLog: () => invoke('clear_security_log'),
    getDiagSummary: () => invoke('get_diag_summary'),
    exportDiagSummaryTxt: (text) => invoke('export_diag_summary_txt', { text }),
    getTotpStatus: () => invoke('get_totp_status'),
    startTotpSetup: () => invoke('start_totp_setup'),
    confirmTotpSetup: (secretBase32, code, mode) => withAuthMode(mode, (known) => invoke('confirm_totp_setup', { secretBase32, code, mode: known })),
    setUnattendedAuthMode: (mode) => withAuthMode(mode, (known) => invoke('set_unattended_auth_mode', { mode: known })),
    disableTotp: () => invoke('disable_totp'),
    issueOneTimeCode: (ttlSecs, viewOnly) => invoke('issue_one_time_code', { ttlSecs, viewOnly }),
    listOneTimeCodes: () => invoke('list_one_time_codes'),
    revokeOneTimeCode: (id) => invoke('revoke_one_time_code', { id }),
    getSettingsAccess: () => invoke('get_settings_access'),
    getSettingsProtection: () => invoke('get_settings_protection'),
    // 확인 번호가 없으면 0 으로 바꿔 보내지 않음: 다른 창에서 바뀌었다는 틀린 안내가 나옴
    setSettingsProtection: (expectedRevision, remote, local, fromService) => (Number.isSafeInteger(expectedRevision) && expectedRevision >= 0
      ? toHost('set_settings_protection', { expectedRevision, remote, local }, fromService)
      : Promise.reject(new Error('설정 보호 상태를 확인하지 못해 바꾸지 않았습니다 · 설정을 닫았다가 다시 여세요'))),
    // pause = the number of the pause that was on show when the PIN or OTP was asked for, if any. Once it is over, nothing is checked.
    unlockSettings: (pin, otp, fromService, pause) => toHost('unlock_settings', {
      pin: pin || null,
      otp: otp || null,
      pause: pause ?? null,
    }, fromService),
    lockSettings: () => invoke('lock_settings'),
    // ownerMessage: 운영체제 본인 확인 창에 보일 문구
    recoverSettingsProtection: (clearCredentials, ownerMessage, fromService) => toHost('recover_settings_protection', {
      clearCredentials,
      ownerMessage,
    }, fromService),
    sendPointerPing: (sessionId, monitorId, normX, normY) => invoke('send_pointer_ping', {
      sessionId,
      monitorId,
      normX: clampNorm10k(normX),
      normY: clampNorm10k(normY),
    }),
  };

  /* '지원함'만 기억한다. GPU 프로세스 재시작 같은 일시적 실패를 기억하면 앱을 다시 켤 때까지 모든 연결에서 코덱이 빠진다. */
  function rememberSupported(probe) {
    let pending = null;
    return () => {
      if (!pending) {
        const run = probe().catch(() => false).then((ok) => {
          if (!ok && pending === run) pending = null;
          return ok;
        });
        pending = run;
      }
      return pending;
    };
  }

  /* R-05: WebCodecs H.264 디코드 가능 여부 확인(1080p Level 4.0 기준 · HW → SW → no-preference 폴백) */
  const detectH264 = rememberSupported(async () => {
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
  });

  /* M0-S3: WebCodecs HEVC Annex-B HW 디코드 가능 여부 프로브 (prefer-hardware 전용, description 생략) */
  const detectHevc = rememberSupported(async () => {
    if (TD.frame && typeof TD.frame.probeHevc === 'function') {
      return !!(await TD.frame.probeHevc(1920, 1080));
    }
    const VD = window.VideoDecoder;
    if (typeof VD !== 'function' || typeof VD.isConfigSupported !== 'function') return false;
    for (const codec of ['hev1.1.6.L120.90', 'hvc1.1.6.L120.B0']) {
      try {
        const r = await VD.isConfigSupported({
          codec,
          codedWidth: 1920,
          codedHeight: 1080,
          hardwareAcceleration: 'prefer-hardware',
          optimizeForLatency: true,
        });
        if (r && r.supported) return true;
      } catch (e) { /* 다음 후보 */ }
    }
    return false;
  });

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

  function unregisterWindow(sessionId) {
    if (!isTauri && TD.mock && typeof TD.mock.unregisterWindow === 'function') {
      TD.mock.unregisterWindow(sessionId);
    }
  }

  TD.ipc = Object.assign(api, { invoke, listen, isTauri, COMMANDS, EVENTS, errText, alertText, rawErr, sessionGone, win, applyTheme, detectH264, detectHevc, onDragDrop, unregisterWindow });
})();

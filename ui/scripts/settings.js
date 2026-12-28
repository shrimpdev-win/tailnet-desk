/* 설정 v0.4.0 — LivingScape 2패인 글래스 시트 (760 × min(540, 창)).
 * v0.4: 탭 마우스 클릭은 포커스를 강제하지 않음(pick(id, origin)) · 언어 카드(균일 그리드 + 오른쪽 i-check) ·
 *       원격 수신 보안 › 파일 전송(받은 파일 저장 위치) · 시스템 › 가상 모니터(실제/가상 수 · 드라이버 상태 · 설치 · 추가/제거 · 정책 3종).
 * 왼쪽 176px 세로 내비(↑↓ · Home · End) / 오른쪽 h3 + 묶음 카드. 행 라벨 400 · 최소 34px · 컨트롤 오른쪽 정렬.
 * 원형 ? 버튼 0개: 긴 설명은 라벨 툴팁(키보드 포커스 가능) + 짧은 보조 문구. 상태는 점 + 글자.
 * v1.2: 기기 관리 탭 — 기본 수신 정책 · PC별 접근(PC마다 한 줄) · 24시간 인증 유지 기기. 원격 수신 보안에는 기기 목록을 두지 않음.
 * v0.3: 화면 · 언어 탭(5개 라디오) · 스위치는 IPC 동안 aria-busy + 비활성, 실패하면 그 행 아래 오류 + [다시 시도] (B1)
 *       승인 팝업 = 항상 켜짐(B2, host.authModes) · 클립보드 자동 동기화 / 원격 PC 클립보드 자동 공유 · 버전 배지. */
(function () {
  'use strict';
  const TD = window.TD;
  const { h, ipc } = { h: TD.h, ipc: TD.ipc };
  const t = TD.t;
  const TABS = [
    { id: 'host', label: '원격 수신 보안', icon: 'shield' },
    { id: 'devices', label: '기기 관리', icon: 'monitor' },
    { id: 'security', label: '보안 기록', icon: 'history' },
    { id: 'system', label: '시스템 · VDD', icon: 'settings' },
    { id: 'display', label: '화면 · 언어', icon: 'globe' },
    { id: 'about', label: '정보', icon: 'info' },
  ];
  const APP_VERSION = '1.4.0';
  const SOURCE_URL = 'https://github.com/shrimpdev-win/tailnet-desk';
  const LAST_KEY = 'td.settingsTab';
  const LANGS = ['system', 'ko', 'en', 'zh', 'ja'];
  let ctx = {
    getApp: () => null,
    onChange: () => {},
    peerName: (peerId, fallback) => TD.safeDisplay(fallback || peerId),
    inboundNote: () => '',
    applyViewOnly: async () => false,
    listKnown: () => true,
    readHost: async () => {},
  };
  let cur = null;
  let installTimedOut = false;
  let disarmTickTimer = 0;
  let shownState; // the name of what is drawn. It is only sent back, never read
  let secCtrl = null;
  let hostAuthCtrl = null;
  let hostAuthMount = null; // 같은 탭을 다시 그릴 때 재사용하는 호스트 인증 섹션 마운트
  // totpFailed: 마지막 OTP 상태 조회의 실패와 그때 있던 값. 그 뒤에 온 새 값은 다시 믿음
  const authState = { totpLoaded: false, codesLoaded: false, totpFailed: null, codes: [], codesError: '', error: '', busy: {} };
  const secState = { tab: 'access', showIp: false, viewMode: 'grouped', expandedId: null, loaded: false, loading: false, entries: [], diagSummary: null, logRead: false, diagRead: false, logError: '', diagError: '', error: '', busy: {} };
  let totpRead = null, codesRead = null, secRead = null; // 진행 중인 조회 — 설정을 닫으면 비우고, 그 뒤에 온 응답은 버림
  const errs = {}; // 행 키 → { msg, retry } — 실패한 행 아래 인라인 오류
  const pendingSwitches = new Map();
  // Hosting starts with the options as they are, but a row shows its new value while that is only on its way.
  const STARTS = ['host', 'preLoginAccess'];
  const optionOnItsWay = () => busy.has('disarmAt') || [...pendingSwitches.keys()].some((key) => key !== 'firewall' && !STARTS.includes(key));
  const busy = new Set(); // IPC 진행 중인 행 키

  const lbl = (text, tip, sub) => h('span', { class: 'lbl' }, [
    h('span', { class: 'lbl-t', text, attrs: tip ? { 'data-tip': tip, tabindex: '0' } : null }),
    sub instanceof Node ? sub : sub ? h('small', { class: 'lbl-sub', text: sub, attrs: (tip || sub.length > 26) ? { 'data-tip': tip || sub } : null }) : null,
  ]);
  /* 주소가 앞에 오는 보조 줄 — 주소만 PC 목록과 같은 고정폭 글꼴, 상태 문구는 본문 글꼴 */
  const ipSub = (ip, parts) => {
    const rest = parts.filter(Boolean).join(' · '), full = [ip, rest].filter(Boolean).join(' · ');
    return full ? h('small', { class: 'lbl-sub', attrs: full.length > 26 ? { 'data-tip': full } : null }, [
      ip ? h('span', { class: 'mono', text: ip }) : null, ip && rest ? ' · ' + rest : rest,
    ].filter(Boolean)) : null;
  };
  /* kv(라벨, 툴팁, 컨트롤, 보조, 행키) — 행키가 있고 그 행이 실패했으면 바로 아래에 오류 줄 */
  // Nobody knows whether the change was made, so [다시 시도] could undo or repeat it.
  const stateChanged = (e) => TD.i18n.code(ipc.rawErr(e)) === 'host.stateChanged';
  const unclear = (e) => ['prelogin.unclear', 'prelogin.timeout', 'host.elevationUnclear'].includes(TD.i18n.code(ipc.rawErr(e)));
  // The administrator helper may have committed before its reply was lost.
  // Invalidate reads started before it finished, then ask for the actual state, never replay the write.
  function refreshElevatedState() {
    hostSyncNeeded = true;
    ctx.onHostMutated?.();
    ctx.onAccessMutated?.();
    void ctx.readHost();
  }
  // Not saved here, but the service may have it. Read what it has, whether or not news of it arrived.
  const readIfOutOfStep = (e) => { if (TD.i18n.code(ipc.rawErr(e)) === 'preferences.outOfStep') { hostSyncNeeded = true; void ctx.readHost(); } };
  const errRow = (key) => {
    const er = key && errs[key];
    if (!er) return null;
    return h('div', { class: 'kv-err', attrs: { role: 'alert' } }, [
      TD.icon('warn', true), h('span', { class: 'grow', text: er.msg }),
      er.retry ? h('button', { class: 'btn ghost sm', type: 'button', text: t('다시 시도'), disabled: !!er.waits?.(), on: { click: () => { if (er.waits?.()) return; delete errs[key]; er.retry(); } } }) : null,
    ]);
  };
  const kv = (label, tip, control, sub, key) => {
    const row = h('div', { class: 'kv', data: key ? { row: key } : null }, [lbl(label, tip, sub), h('span', { class: 'val' }, [control])]);
    const er = errRow(key);
    return er ? [row, er] : row;
  };
  /* 켜면 무엇이 가능해지는지 알고 켜야 하는 설정 — 설명을 제목 아래에 줄임 없이 보여 줌 */
  const explained = (row) => { (Array.isArray(row) ? row[0] : row).classList.add('explain'); return row; };
  /* 진행 중 표시 + 실패 시 그 행 아래 오류 — 버튼형 동작 공용 */
  async function act(key, fn, okMsg) {
    if (busy.has(key)) return undefined;
    const sheet = dlg;
    busy.add(key); delete errs[key]; render();
    try {
      const r = await fn();
      busy.delete(key);
      const msg = typeof okMsg === 'function' ? okMsg(r) : okMsg;
      if (msg) TD.toast(msg, 'ok', { key: 'set:' + key });
      render();
      return r;
    } catch (e) {
      busy.delete(key);
      readIfOutOfStep(e);
      if (key === 'vddInstall' && TD.i18n.code(ipc.rawErr(e)) === 'vdd.installTimeout') installTimedOut = true;
      else if (dlg !== sheet) TD.toast(ipc.errText(e), 'err', { key: 'set:' + key }); // that window is gone, and its row with it
      else errs[key] = { msg: ipc.errText(e), retry: unclear(e) ? null : () => act(key, fn, okMsg), unread: !!e?.unread, waits: () => (key === 'disarmAt' && hostUnread(ctx.getApp())) || (/^vdd(Add|Rm)/.test(key) && (vddFailed || vddOld)) };
      render();
      return undefined;
    } finally { if (vddOld && VDD_CHANGE.test(key) && vddShown()) void lookVdd(); } // nothing was read while it ran
  }
  const actBtn = (key, label, fn, o) => {
    const x = o || {};
    const pending = busy.has(key);
    const b = h('button', { class: 'btn sm' + (x.cls ? ' ' + x.cls : ''), type: 'button', id: x.id, disabled: !!x.disabled || pending, attrs: { 'aria-label': x.aria || null, 'aria-busy': pending ? 'true' : null, 'data-tip': x.tip || null }, on: { click: fn } }, [x.icon ? TD.icon(x.icon, true) : null, label]);
    return b;
  };
  const text = (s, mono, tip) => h('span', { class: 'val-text ell' + (mono ? ' mono' : ''), text: s, attrs: tip || s.length > 28 ? { 'data-tip': tip || s } : null });
  const group = (title, rows) => h('section', { class: 'set-group', attrs: { 'aria-label': title } }, [h('h4', { class: 'set-gh', text: title }), h('div', { class: 'set-card' }, [].concat(...rows.filter(Boolean)))]);

  /* 이 부분을 그리는 모듈이 없음: 조용히 빼지 않고 이유와 [다시 시도]를 보여 줌 */
  const missingModule = (name, title) => group(title, [h('div', { class: 'kv-err', attrs: { role: 'alert' }, data: { module: name } }, [
    TD.icon('warn', true), h('span', { class: 'grow', text: t(errs['module-' + name]
      ? '다시 시도했지만 불러오지 못했습니다 · 앱을 다시 시작하세요'
      : '앱 화면의 일부를 불러오지 못했습니다 · 다시 시도하거나 앱을 다시 시작하세요') }),
    actBtn('module-' + name, t('다시 시도'), () => act('module-' + name, () => TD.needModule(name)), { cls: 'ghost' }),
  ])]);

  /* While sharing is paused for a PC that is not trusted, the settings are open but a change that lowers the protection
   * still needs the PIN or OTP. Ask for it once and send the same change again. In any other case the refusal stands. */
  const sentAt = new WeakMap(); // answer → the host revision when its request was sent
  let proved = false; // locked again when the settings close
  // The PIN or OTP was accepted after the user had cancelled: nobody asked for this unlock any more.
  async function lockAgain() {
    try {
      const access = await ipc.lockSettings();
      const app = ctx.getApp();
      if (app?.host && access) app.host.settingsAccess = access;
    } catch (e) { TD.toast(ipc.errText(e), 'err', { key: 'set:gate' }); }
    ctx.onChange();
    render();
  }
  // The number of the pause that is on show while the PIN or OTP is asked for. It stays after a resume, so it counts only
  // while the page shows that sharing is paused. An older service has none.
  const shownPause = () => {
    const app = ctx.getApp(), hs = app?.hostSession;
    return hs?.privacyPaused && !app.host?.connectionUnchecked ? hs.pause ?? null : null;
  };
  /* If that pause is over, the service has checked nothing: it was no wrong PIN. The state is read again, and `moved` tells
   * the window that what it asked for is no longer what is on show. */
  async function unlock(pin, otp, fromService, pause) {
    try { return await ipc.unlockSettings(pin, otp, fromService, pause); }
    catch (e) {
      if (!stateChanged(e)) throw e;
      hostSyncNeeded = true;
      void ctx.readHost();
      throw Object.assign(new Error('그사이 연결 상태가 바뀌어 PIN이나 OTP를 확인하지 않았습니다 · 지금 표시된 상태를 확인한 뒤 다시 시도하세요'), { moved: true });
    }
  }
  // `closed` tells that the window the change was made in is gone: the user gave it up, so nothing is asked or sent for it.
  // The same goes for the settings window itself, also when a new one is open by the time the refusal arrives.
  // `outside`: a change made in the launcher window, without the settings. No window ends that unlock, so it is locked again
  // right after the change, and the PIN or OTP may also be the one that the settings themselves are locked with.
  // `check` throws if the PIN or OTP must not be sent any more.
  // `reconcile` is null when the operation already handles its own read-back.
  async function withProof(change, closed = () => false, { outside = false, check = () => {}, reconcile = refreshElevatedState } = {}) {
    const open = dlg;
    const send = async () => {
      const rev = getHostRev();
      let answer;
      try { answer = await change(); }
      catch (e) {
        if (reconcile && unclear(e)) reconcile(e);
        throw e;
      }
      if (answer && typeof answer === 'object') sentAt.set(answer, rev);
      return answer;
    };
    try { return await send(); }
    catch (refusal) {
      if (!(open || outside) || dlg !== open || closed() || !ipc.rawErr(refusal).startsWith('[td:settings.authRequired]')) throw refusal;
      const access = await fetchAccess().catch(() => null);
      const need = access?.weakenGate;
      const reachable = isGateOpen(access) || (!open && access?.gate?.state === 'authenticationRequired');
      const dialogs = TD.settingsAccess || await TD.needModule('settingsAccess').catch(() => null);
      if (!dialogs || dlg !== open || closed() || !reachable || need?.state !== 'authenticationRequired' || !(need.pin || need.totp)) throw refusal;
      const locked = dialogs.lockAsks(access); // if not, a remote connection is the reason
      const pause = shownPause();
      await new Promise((resolve, reject) => {
        dialogs.openVerifyDialog({
          title: locked ? t('설정 잠금 해제') : t('변경 확인'),
          reason: locked ? t('이 PC의 설정이 잠겨 있습니다.') : t('원격 연결이 있어 한 번 더 확인합니다.'),
          result: '{what} 입력하면 변경이 저장됩니다.',
          requirePin: !!need.pin,
          requireTotp: !!need.totp,
          hostUnix: access.hostUnix,
          fetchHostUnix: async () => (await fetchAccess().catch(() => null))?.hostUnix || null,
          confirmLabel: t('확인 후 적용'),
          t,
          onSubmit: async ({ pin, otp, isClosed }) => {
            check();
            let next;
            try { next = await unlock(pin, otp, whose(access), pause); }
            catch (e) { if (!e.moved) throw e; reject(e); return; } // the change is not made, and says why
            if (isClosed() || closed() || dlg !== open) { await lockAgain(); return; }
            proved = !!open;
            const app = ctx.getApp();
            if (app?.host && next) app.host.settingsAccess = next;
            resolve();
          },
          onClose: () => reject(refusal),
        });
      });
      if (open) return send();
      try { return await send(); }
      finally { await lockAgain(); }
    }
  }
  async function guard(fn, okMsg) {
    try { const r = await withProof(fn); if (okMsg) TD.toast(okMsg, 'ok'); return r; }
    catch (e) { TD.toast(ipc.errText(e), 'err'); return undefined; }
  }
  /* B1: 스위치 행 IPC — 진행 중 aria-busy · 비활성(낙관적 표시), 실패 시 원래 값으로 되돌리고 그 행 아래 오류 + [다시 시도] */
  /* Is it so, after the answer was taken over or dropped for newer news? If not, it was changed again elsewhere: the panel
   * shows that, and there is no success to tell. The news of the own change comes before its answer, so a dropped answer
   * alone says nothing. */
  const onShow = (answer, field, want) => [answer, ctx.getApp()?.host].every((host) => !host || (host[field] ?? null) === want);
  const HOST_FIELDS = { host: 'enabled', preLoginAccess: 'preLoginAccessEnabled', firewall: 'firewallRuleActive' }; // the others have the name of their switch
  /* There is a rule of ours, but it cannot be read now or is not known to let others in. The switch only knows rules that do, so this one needs its own button. */
  const unreadRule = (host) => !!host?.enabled && !host.firewallRuleActive && host.firewallRuleExists === true;
  /* These options of a host that an administrator set up: Windows asks for an administrator (UAC) at each change. The
   * answer can take long, and it can be "no". What the host has now is read afterwards, whatever came of it. */
  const CONFIRMED = ['clipShare', 'vddAuto', 'vddRemote', 'vddCleanup', 'allowUacControl'];
  const confirms = (key) => CONFIRMED.includes(key) && ctx.getApp()?.host?.optionsNeedConfirmation === true;
  const UNCONFIRMED = '설정이 바뀌었는지 확인하지 못했습니다 · 지금 표시된 값을 확인하세요';
  const CONFIRM_ERRORS = { // the helper is also the one for access before sign-in, whose texts name that
    'host.stateChanged': '그사이 설정이 바뀌어 적용하지 않았습니다 · 지금 값을 확인하고 다시 누르세요',
    'prelogin.unclear': UNCONFIRMED, 'prelogin.timeout': UNCONFIRMED, 'prelogin.failed': '설정을 저장하지 못했습니다',
  };
  function switchRow(key, label, on, call, opts) {
    const o = opts || {};
    const waits = (want) => (STARTS.includes(key) ? want && (optionOnItsWay() || hostUnread(ctx.getApp())) : hostUnread(ctx.getApp())); // never when switching off what lets others in
    const run = async (want) => {
      if (busy.has(key) || waits(want)) return;
      const sheet = dlg, asks = confirms(key), pressedIn = shownState; // stays the same when the change is sent again after a PIN
      busy.add(key);
      pendingSwitches.set(key, want);
      delete errs[key];
      render();
      try {
        const r = await withProof(() => call(want, pressedIn, asks), undefined, { reconcile: null });
        pendingSwitches.delete(key);
        busy.delete(key);
        if (o.done) o.done(r); else render();
        if (o.ok && onShow(r, HOST_FIELDS[key] || key, want) && !(o.leftover && o.leftover(want))) TD.toast(o.ok(want), 'ok', { key: 'set:' + key });
      } catch (e) {
        busy.delete(key);
        pendingSwitches.delete(key);
        // The helper may still finish. Until the host is read again nobody knows whether it is on; a reading already on its way is too old.
        if (asks) { hostSyncNeeded = true; void ctx.readHost(); }
        else if (key === 'preLoginAccess' && unclear(e) && ctx.getApp()?.host) { ctx.getApp().host.preLoginUnclear = true; ctx.onHostMutated?.(); hostSyncNeeded = true; }
        else if (unclear(e)) {
          if (key === 'host' && ctx.getApp()?.host) { ctx.getApp().host.hostUnclear = true; ctx.onChange(); }
          refreshElevatedState();
        }
        // It may be on now. The next reading tells.
        if (key === 'host' && want && TD.i18n.code(ipc.rawErr(e)) === 'host.unchecked' && ctx.getApp()?.host) { ctx.getApp().host.hostUnclear = true; ctx.onHostMutated?.(); ctx.onChange(); void ctx.readHost(); }
        // Nothing was switched on. The user looks at the new values first, so nothing here presses again.
        if (stateChanged(e) && !asks) { hostSyncNeeded = true; void ctx.readHost(); }
        readIfOutOfStep(e);
        const code = TD.i18n.code(ipc.rawErr(e));
        const msg = (asks && CONFIRM_ERRORS[code] && t(CONFIRM_ERRORS[code])) || ipc.errText(e);
        if (dlg !== sheet) {
          TD.toast(msg, 'err', { key: 'set:' + key });
          render();
          return;
        }
        errs[key] = { msg, retry: unclear(e) || stateChanged(e) ? null : () => run(want), waits: () => waits(want) };
        render();
        const f = document.querySelector(`.set-pane [data-row="${key}"] + .kv-err button`); if (f) f.focus();
      }
    };
    const pending = busy.has(key);
    // 켜짐도 꺼짐도 사실로 보이지 않게 스위치 대신 끄는 버튼만 둠 (role=switch 의 mixed 는 꺼짐으로 읽힘). id 가 같아 초점은 남음
    if (o.unknown) return h('button', { type: 'button', class: 'btn sm', id: 'sw-' + key, text: t('꺼 두기'), disabled: pending,
      attrs: { 'aria-label': label + ' · ' + t('꺼 두기'), 'aria-busy': pending ? 'true' : null }, on: { click: () => run(false) } });
    if (hostUnread(ctx.getApp())) return doubtBadge(ctx.getApp());
    const sw = TD.switchBtn(on, label, (want) => run(want), { id: 'sw-' + key, disabled: o.disabled || pending || waits(!on) });
    if (pending) { sw.setAttribute('aria-busy', 'true'); sw.setAttribute('aria-checked', String(pendingSwitches.get(key))); }
    if (o.remove) sw.setAttribute('aria-label', label + ' · ' + o.note); // it reads as off, but nobody knows
    if (o.but) sw.setAttribute('aria-label', label + ' · ' + o.but); // it reads as on, but that is not all
    if (confirms(key)) {
      const tip = t('바꾸려면 Windows 관리자 확인(UAC)이 필요합니다');
      sw.dataset.tip = tip; // read out as the description; the name stays
      return h('span', { class: 'acts2' }, [h('span', { class: 'needs-admin', attrs: { 'data-tip': tip, 'aria-hidden': 'true' } }, [TD.icon('shield', true)]), sw]);
    }
    if (o.remove) return h('span', { class: 'acts2' }, [h('button', { type: 'button', class: 'btn sm', id: 'rm-' + key, text: o.remove, disabled: pending || waits(false),
      attrs: { 'aria-label': label + ' · ' + o.remove, 'aria-busy': pending ? 'true' : null }, on: { click: () => run(false) } }), sw]);
    return sw;
  }

  /* What is known about the service. `serviceRuns` is what Windows says: false if it is stopped or not installed, left out
   * if Windows does not say. If only the status failed, the host tells: what was read from the service came from a running one. */
  function serviceState(app) {
    const s = app.service, doubt = hostDoubt(app);
    if (s?.runningAsSystem) return 'running';
    if (s?.serviceRuns === false) return 'missing';
    if (!app.host || doubt === 'checking') return 'checking';
    return !doubt ? 'running' : s?.serviceRuns ? 'silent' : 'unknown';
  }
  /* Remote access is on, but nobody can connect now. The host says why, or nothing if all is well. */
  const TURN_ON_AGAIN = '원격 허용을 껐다가 다시 켜거나 PC를 다시 시작하세요.';
  const NOT_RECEIVING = new Map([
    ['tailscale', ['Tailscale이 꺼져 있거나 응답하지 않습니다.', 'Tailscale 앱에서 연결을 켜 주세요.']],
    // Nothing in the app makes a new key, but the file may only be busy for a while.
    ['identity', ['이 PC를 증명하는 보안 키를 읽을 수 없습니다.', 'PC를 다시 시작하세요.']],
    ['port', ['다른 프로그램이 포트를 쓰고 있거나 Windows가 막아 연결을 받을 수 없습니다.', TURN_ON_AGAIN]],
    ['worker', ['연결을 받는 프로그램을 시작할 수 없습니다.', TURN_ON_AGAIN]],
    ['other', ['연결을 받지 못하는 이유를 알 수 없습니다.', TURN_ON_AGAIN]],
  ]);
  function notReceiving(app) {
    const said = app?.host?.notReceiving;
    if (!said || !app.host.enabled || hostDoubt(app)) return null;
    const why = NOT_RECEIVING.has(said) ? said : 'other', [reason, advice] = NOT_RECEIVING.get(why).map((text) => t(text));
    return { why, reason, advice, short: t('연결을 받지 못함'), long: t('원격 허용은 켜져 있지만 지금은 다른 PC가 연결할 수 없습니다') };
  }
  /* 주의가 필요한 분류 → 내비 · 타이틀바 ⚙ 에 주황 점 */
  function warnings(app) {
    const w = {};
    if (!app) return w;
    const host = app.host || {}, v = app.virtualDisplay, s = app.service;
    if (notReceiving(app)) w.host = notReceiving(app).long;
    else if (host.enabled && !host.firewallRuleActive) w.host = unreadRule(host) ? t('방화벽 규칙이 연결을 허용하는지 확인되지 않았습니다') : t('방화벽 규칙이 꺼져 있습니다');
    const service = serviceState(app);
    if (service === 'missing') w.system = t('TailnetDeskSvc가 실행되고 있지 않습니다');
    else if (service === 'silent') w.system = t('TailnetDeskSvc가 응답하지 않습니다');
    else if (v && v.headlessDetected && !v.detected) w.system = t('가상 모니터가 필요합니다');
    return w;
  }

  function activeRememberedDevices(app) {
    const now = Date.now();
    return (app.deviceAccess?.host?.devices || []).filter((item) => item.expiresAtUnix * 1000 > now);
  }

  async function revokeAllRememberedDevices(app) {
    const targets = activeRememberedDevices(app).map((item) => item.id);
    let firstErr = null;
    try {
      for (const id of targets) {
        try {
          app.deviceAccess.host = await withProof(() => ipc.revokeRememberedDevice(id));
          ctx.onAccessMutated?.();
        } catch (err) {
          if (unclear(err) || TD.i18n.code(ipc.rawErr(err)) === 'prelogin.uacCancelled') throw err;
          if (!firstErr) firstErr = err;
        }
      }
    } finally {
      ctx.onChange();
    }
    if (firstErr) throw firstErr;
  }

  function rememberRows(app) {
    const policy = app.deviceAccess?.host;
    const key = 'remember-policy';
    const label = t('24시간 인증 유지');
    if (!policy) return [kv(label, null, TD.badge(t('사용 불가'), ''), t('Windows 로그인 상태와 앱 및 서비스 버전을 확인하세요.'), key)];
    const policyControl = TD.seg(label, [
      { value: 'always', label: t('매번 확인') },
      { value: 'day', label: t('허용') },
    ], policy.enabled ? 'day' : 'always', (value) => {
      const enabled = value === 'day';
      if (enabled === policy.enabled) return;
      act(key, async () => {
        app.deviceAccess.host = await withProof(() => ipc.setRememberPolicy(enabled));
        ctx.onAccessMutated?.();
        ctx.onChange();
      });
    });
    policyControl.classList.add('remember-policy');
    if (busy.has(key)) {
      policyControl.setAttribute('aria-busy', 'true');
      for (const button of policyControl.querySelectorAll('button')) button.disabled = true;
    }
    const help = policy.enabled
      ? t('매번 확인으로 바꾸거나 원격 허용을 끄거나 PIN을 변경·해제하면 모든 기기의 24시간 인증 유지가 철회됩니다.')
      : t('허용하면 승인이나 무인 인증(PIN · OTP) 후 재인증을 건너뛸 수 있습니다. 원격 허용 설정은 바뀌지 않습니다.');
    const recoverySub = policy.enabled && app.host?.recovery?.reauthorizeDevices
      ? t('이전에 허용한 기기는 다음 연결 때 다시 인증해야 합니다.') : null;
    return [kv(label, help, policyControl, recoverySub, key)];
  }

  /* ---------- 기기 관리 ---------- */
  const INBOUND = [
    { value: 'default', label: '기본' },
    { value: 'trusted', label: '신뢰(허용)' },
    { value: 'alwaysApprove', label: '항상 승인' },
    { value: 'blocked', label: '수신 차단' },
  ];
  const RULE_BADGE = { trusted: ['신뢰', 'ok'], alwaysApprove: ['항상 승인', 'vio'], blocked: ['수신 차단', 'err'] };
  const SEARCH_FROM = 6; // PC 가 5대를 넘으면 검색 칸을 보임
  let peerFilter = 'all', peerQuery = '', composing = false;
  const unavailable = (label, key) => kv(label, null, TD.badge(t('사용 불가'), ''), t('Windows 로그인 상태와 앱 및 서비스 버전을 확인하세요.'), key);

  const NO_TAGS = { network: '', dnsSuffix: '', tags: [], blockedTags: [], disabled: false };
  const TAG_KEY = 'tag-policy';
  const TAG_LIMIT = 32;
  let tagDraft = null;
  const sameTailnet = (a, b) => a.network === b.network && a.dnsSuffix === b.dnsSuffix;
  const sameTagOwner = (a, b) => sameTailnet(a, b) && a.self === b.self;
  // Keep a snapshot for the confirmation and any subsequent PIN/OTP challenge.
  const normalizeTagPolicy = (policy) => ({
    network: policy.network || '',
    dnsSuffix: policy.dnsSuffix || '',
    tags: policy.tags.slice(),
    blockedTags: policy.blockedTags?.slice() || [],
    ...(policy.inactiveTags?.length ? { inactiveTags: policy.inactiveTags.slice() } : {}),
    disabled: !!policy.disabled,
  });
  const hasTagRules = (policy) => !!(policy.tags.length || policy.blockedTags.length);
  const scopeName = ({ network, dnsSuffix }) => network === dnsSuffix ? network : network + ' (' + dnsSuffix + ')';
  function formatTagSummary(policy) {
    const parts = [];
    const names = (tags) => tags.map((tag) => policy.inactiveTags?.includes(tag) ? t('{tag} (꺼짐)', { tag }) : tag).join(', ');
    if (policy.disabled) parts.push(t('일시 중지'));
    if (policy.tags.length) parts.push(t('허용') + ': ' + names(policy.tags));
    if (policy.blockedTags.length) parts.push(t('차단') + ': ' + names(policy.blockedTags));
    return parts.join(' · ');
  }

  function tagState(app) {
    const host = app?.deviceAccess?.host, tn = app?.tailnet;
    const supported = host?.peerTagPolicySupported === true;
    const unavailable = !!tn?.peerTagPolicyUnavailable || (supported && !TD.peerTags.valid(host.peerTagPolicy));
    const saved = !unavailable && supported ? normalizeTagPolicy(host.peerTagPolicy) : NO_TAGS;
    const hasEntries = hasTagRules(saved), masterOn = hasEntries && !saved.disabled;
    const effective = TD.peerTags.effective(saved);
    const network = tn?.tailnetName || '', dnsSuffix = tn?.tagDnsSuffix || '';
    const ready = !!(network && dnsSuffix && !unavailable && ctx.listKnown() && Array.isArray(tn.tagGroups));
    const other = hasEntries && ready && (network !== saved.network || dnsSuffix !== saved.dnsSuffix);
    return {
      network, dnsSuffix, self: tn?.selfPeerId, saved, hasEntries, masterOn, effective,
      restricted: hasTagRules(effective), unavailable, ready, other, supported, tagGroups: tn?.tagGroups,
    };
  }

  function readPeerTag(value, registry) {
    const token = value.trim();
    if (!token) return {};
    if (/[,\s]/.test(token)) return { error: t('태그를 하나씩 입력하세요.') };
    // Check ASCII before lowercasing so a Unicode lookalike cannot turn into a valid tag.
    const tag = /^[\x00-\x7f]+$/.test(token) ? 'tag:' + token.replace(/^tag:/i, '').toLowerCase() : '';
    if (!TD.peerTags.validTag(tag)) return { error: t('영문자로 시작하고 영문자·숫자·하이픈을 63자까지 쓰세요.') };
    if (registry.tags.includes(tag) || registry.blockedTags.includes(tag)) return { error: t('이미 등록된 태그입니다') };
    if (registry.tags.length + registry.blockedTags.length >= TAG_LIMIT) return { error: t('태그는 최대 32개까지 등록할 수 있습니다.') };
    return { tag };
  }

  function changePeerTags(state, rawPolicy, opts = {}) {
    if (!dlg || busy.has(TAG_KEY)) return;
    const policy = normalizeTagPolicy(rawPolicy);
    const sheet = dlg;
    const next = TD.peerTags.effective(policy);
    const restricted = hasTagRules(next);
    const clear = !hasTagRules(policy);
    const pausing = state.masterOn && policy.disabled;
    const count = restricted && state.ready ? ctx.previewPeerTags(next.tags, next.blockedTags) : null;
    const closed = () => closing || dlg !== sheet || cur !== 'devices';
    const sameSource = (now) => now.supported && state.unavailable === now.unavailable && TD.peerTags.sameRules(state.saved, now.saved);
    const validScope = (now) => sameTagOwner(state, now) && (clear || pausing || now.ready);
    // Recheck what was on screen before a proof and before each send, including retries.
    const check = () => {
      const now = tagState(ctx.getApp());
      if (closed() || !sameSource(now)) {
        throw new Error('태그 제한 설정이 바뀌었습니다. 설정을 확인하고 다시 시도하세요.');
      }
      if (!validScope(now)) throw new Error('현재 테일넷을 다시 확인하세요.');
      if (restricted && (count == null || count !== ctx.previewPeerTags(next.tags, next.blockedTags))) {
        throw new Error('일치하는 PC 수가 바뀌었습니다. 미리보기를 확인하고 다시 시도하세요.');
      }
    };
    const restoreFocus = () => {
      const target = opts.focusSelector && panel.querySelector(opts.focusSelector);
      (target && !target.disabled ? target : panel.querySelector('#peer-tag-allow'))?.focus();
    };
    const save = async () => {
      if (closed() || busy.has(TAG_KEY)) return;
      busy.add(TAG_KEY); delete errs[TAG_KEY]; render();
      try {
        const ended = await withProof(() => { check(); return ctx.applyPeerTagPolicy(policy); }, closed, { check, reconcile: null });
        const now = tagState(ctx.getApp());
        if (!now.supported || now.unavailable) throw new Error('Peer tag policy unavailable');
        if (!TD.peerTags.sameRules(now.saved, policy)) throw new Error('태그 제한 설정이 바뀌었습니다. 설정을 확인하고 다시 시도하세요.');
        if (restricted && (!now.ready || now.other || !sameTagOwner(state, now))) throw new Error('현재 테일넷을 다시 확인하세요.');
        if (dlg === sheet && opts.clearDraft) tagDraft = null;
        const msg = clear ? t('태그 제한을 해제했습니다')
          : pausing ? t('태그 제한을 일시 중지했습니다')
          : ended ? t('태그 제한을 적용하고 현재 연결을 끊었습니다')
          : restricted ? t('태그 제한을 적용했습니다') : t('태그 목록을 저장했습니다');
        TD.toast(msg, 'ok', { key: TAG_KEY });
      } catch (e) {
        if (closed()) TD.toast(ipc.errText(e), 'err', { key: TAG_KEY });
        else {
          const waits = () => {
            const now = tagState(ctx.getApp());
            return closed() || !sameSource(now) || !validScope(now);
          };
          // An uncertain write may already have succeeded. Never replay it against a different registry.
          errs[TAG_KEY] = { msg: ipc.errText(e), retry: unclear(e) || waits() ? null : () => changePeerTags(state, policy, opts), waits };
        }
      } finally {
        busy.delete(TAG_KEY);
        render();
        if (!closed() && document.activeElement === panel) {
          const retry = panel.querySelector('#peer-tag-access .kv-err button:enabled');
          if (retry) retry.focus(); else restoreFocus();
        }
      }
    };

    const switchingTailnet = !clear && state.hasEntries && !sameTailnet(state.saved, policy);
    const lastAllow = state.effective.tags.length > 0 && !next.tags.length;
    const lastBlock = !state.effective.tags.length && state.effective.blockedTags.length > 0 && !next.blockedTags.length;
    const zeroMatch = restricted && count === 0;
    if (!(zeroMatch || switchingTailnet || pausing || lastAllow || lastBlock || clear)) { void save(); return; }

    const cancel = h('button', { type: 'button', class: 'btn dlg ghost', id: 'cancel-peer-tags', text: t('취소'), on: { click: () => dialog.close('cancel') } });
    const confirmLabel = clear ? t('제한 해제') : pausing ? t('제한 일시 중지') : zeroMatch ? t('그래도 적용') : t('태그 적용');
    const confirm = h('button', {
      type: 'button', class: 'btn dlg danger', id: 'confirm-peer-tags',
      text: confirmLabel,
      on: { click: () => { dialog.close('confirmed'); void save(); } },
    });
    const title = clear ? t('태그 제한을 해제할까요?')
      : pausing ? t('태그 제한을 비활성화할까요?')
      : switchingTailnet ? t('현재 테일넷의 태그로 바꿀까요?')
      : zeroMatch ? t('일치하는 PC가 없습니다')
      : t('태그 제한을 변경할까요?');
    const dialog = TD.dialog({
      role: 'alertdialog', initialFocus: cancel,
      title,
      body: h('div', { class: 'dlg-b', id: 'peer-tag-confirmation' }, [
        switchingTailnet ? h('p', { text: t('현재 테일넷에 태그를 적용하면 이전 테일넷의 제한이 대체됩니다.') }) : null,
        !restricted && (state.restricted || state.unavailable)
          ? h('p', { text: t('태그로 PC 목록과 연결을 제한하지 않습니다. 승인·PIN·차단 규칙은 그대로입니다.') })
          : !switchingTailnet && lastAllow && restricted ? h('p', { text: t('활성 허용 태그가 없어집니다. 차단 태그가 없는 PC는 기존 인증 규칙에 따라 표시되고 연결할 수 있습니다.') })
          : !switchingTailnet && lastBlock && restricted ? h('p', { text: t('마지막 차단 태그가 허용으로 바뀝니다. 이 태그로 차단했던 PC가 표시되고 연결할 수 있습니다.') }) : null,
        pausing ? h('p', { class: 'note', text: t('등록한 태그 목록은 유지되며 언제든 다시 활성화할 수 있습니다.') }) : null,
        zeroMatch ? h('p', { text: t('PC 목록이 비고 모든 수신·발신 연결이 차단됩니다. 기존 연결도 끊길 수 있습니다.') }) : null,
        state.unavailable ? h('p', { class: 'note', text: t('태그 제한 설정을 확인할 수 없습니다.') })
          : state.hasEntries ? h('p', { class: 'note', text: t('저장된 설정: {scope} · {tags}', { scope: scopeName(state.saved), tags: formatTagSummary(state.saved) }) }) : null,
        clear || pausing ? null : h('p', { text: t('변경할 설정: {scope} · {tags}', { scope: scopeName(policy), tags: formatTagSummary(policy) }) }),
      ]),
      foot: h('div', { class: 'dlg-f' }, [cancel, confirm]),
      onClose: () => { if (!closed()) restoreFocus(); },
    });
    dialog.el.setAttribute('aria-describedby', 'peer-tag-confirmation');
  }

  function peerTagGroup(state) {
    const pending = busy.has(TAG_KEY);
    const section = (rows) => {
      const el = group(t('Tailscale 태그 제한'), rows);
      el.id = 'peer-tag-access';
      if (pending) el.setAttribute('aria-busy', 'true');
      return el;
    };
    if (!state.supported) return section([explained(unavailable(t('태그 제한 확인 불가'), TAG_KEY))]);
    if (tagDraft && state.network && state.dnsSuffix && !sameTagOwner(tagDraft, state)) {
      tagDraft = null;
      delete errs[TAG_KEY];
    }
    const errorRow = errRow(TAG_KEY);
    const saved = state.saved;
    const inactive = saved.inactiveTags || [];
    const entries = [
      ...saved.tags.map((tag) => ({ tag, mode: 'allow' })),
      ...saved.blockedTags.map((tag) => ({ tag, mode: 'deny' })),
    ].sort((a, b) => a.tag.localeCompare(b.tag));

    const scopeTip = t('켜진 허용 태그가 있으면 하나 이상 일치하는 PC만 표시하고 연결합니다. 켜진 차단 태그가 우선하며 승인·PIN·차단 규칙은 그대로입니다.');
    const allowTip = t('허용 태그를 켜면 켜진 허용 태그 중 하나가 있는 PC만 표시하고 연결합니다.');
    const denyTip = t('차단 태그를 켜면 허용 태그도 가진 PC까지 차단합니다.');
    const toggleTip = !state.hasEntries
      ? t('태그를 먼저 추가하세요.')
      : t('등록한 태그와 각 태그의 설정을 유지한 채 제한을 일시 중지하거나 다시 켭니다.');
    const count = state.ready && !state.other
      ? ctx.previewPeerTags(state.effective.tags, state.effective.blockedTags)
      : null;
    const matchText = state.unavailable ? t('태그 제한 설정을 확인할 수 없습니다.')
      : state.other ? t('다른 테일넷 규칙 저장됨 ({scope})', { scope: scopeName(saved) })
      : count == null ? t('일치하는 PC: —')
      : state.restricted ? t('일치하는 PC: {n}대', { n: count })
      : state.hasEntries ? t('태그 제한 없음 · 전체 {n}대', { n: count })
      : t('일치하는 PC: 전체 {n}대', { n: count });
    const warning = state.unavailable || (state.restricted && (count == null || count === 0));
    const preview = h('span', {
      class: 'sub tnum' + (warning ? ' tag-warning' : ''),
      id: 'peer-tag-preview',
      text: matchText,
      attrs: { role: 'status', 'aria-atomic': 'true' },
    });

    const toggleSwitch = TD.switchBtn(state.masterOn, t('Tailscale 태그 제한'), (on) => {
      const next = on ? { ...saved, network: state.network, dnsSuffix: state.dnsSuffix, disabled: false }
        : { ...saved, disabled: true };
      changePeerTags(state, next, { focusSelector: '#peer-tag-toggle' });
    }, { id: 'peer-tag-toggle', disabled: pending || state.unavailable || !state.hasEntries || (!state.masterOn && !state.ready) });
    toggleSwitch.dataset.tip = toggleTip;
    toggleSwitch.setAttribute('aria-describedby', 'peer-tag-status peer-tag-preview');
    const statusLabel = h('span', {
      class: 'peer-tag-status' + (state.restricted && !pending && !warning ? ' on' : ''),
      id: 'peer-tag-status',
      text: pending ? t('저장 중…') : state.unavailable ? t('확인 불가')
        : !state.hasEntries ? t('비활성') : saved.disabled ? t('일시 중지')
        : state.restricted ? t('활성') : t('활성 태그 없음'),
    });
    const headRow = h('div', { class: 'kv peer-tag-head' }, [
      h('span', { class: 'lbl', attrs: { 'data-tip': scopeTip, tabindex: '0' } }, [
        h('span', {
          class: 'lbl-t',
          id: 'peer-tag-scope',
          text: state.ready ? t('현재 테일넷: {scope}', { scope: scopeName(state) }) : t('현재 테일넷을 다시 확인하세요.'),
        }),
        preview,
      ]),
      h('span', { class: 'peer-tag-switch-wrap', attrs: { 'data-tip': toggleTip } }, [statusLabel, toggleSwitch]),
    ]);

    const ruleMode = (label, mode, pick, disabled, id) => {
      const seg = TD.seg(label, [
        { value: 'allow', label: t('허용'), tip: allowTip },
        { value: 'deny', label: t('차단'), tip: denyTip },
      ], mode, pick);
      for (const button of seg.querySelectorAll('button')) {
        button.id = id + '-' + button.dataset.v;
        button.disabled = disabled;
      }
      return seg;
    };
    // Never copy the previous tailnet's registry into a new registration.
    const registry = state.other ? NO_TAGS : saved;
    const input = h('input', {
      type: 'text', class: 'field', id: 'peer-tag-allow', disabled: pending || state.unavailable,
      attrs: {
        placeholder: t('studio 또는 tag:studio'),
        'aria-label': t('태그 추가'),
        'aria-describedby': 'peer-tag-scope peer-tag-feedback',
        autocomplete: 'off', spellcheck: 'false', autocapitalize: 'none',
      },
    });
    input.value = tagDraft?.value ?? '';
    let newMode = tagDraft?.mode || 'allow';
    const addMode = ruleMode(t('새 태그 규칙'), newMode, (mode) => {
      newMode = mode;
      for (const button of addMode.querySelectorAll('button')) button.setAttribute('aria-pressed', String(button.dataset.v === mode));
      edit();
    }, pending || state.unavailable, 'peer-tag-new');
    addMode.classList.add('peer-tag-add-mode');
    const feedback = h('span', { id: 'peer-tag-feedback', attrs: { 'aria-live': 'polite' } });
    const submitAdd = () => {
      if (pending || !state.ready) return;
      const { tag } = readPeerTag(input.value, registry);
      if (!tag) return;
      const key = newMode === 'allow' ? 'tags' : 'blockedTags';
      changePeerTags(state, {
        ...registry, network: state.network, dnsSuffix: state.dnsSuffix, disabled: saved.disabled,
        [key]: [...registry[key], tag],
      }, { clearDraft: true });
    };
    const addBtn = actBtn(TAG_KEY, t('추가'), submitAdd, { id: 'add-peer-tag', cls: 'primary' });
    const syncInput = () => {
      const { tag, error } = readPeerTag(input.value, registry);
      input.setAttribute('aria-invalid', String(!!error));
      input.dataset.tip = error || '';
      addBtn.disabled = pending || !state.ready || !tag;
      feedback.textContent = error || (!state.ready ? t('Tailscale에 연결해 현재 테일넷과 태그를 확인하세요.') : t('허용과 차단이 겹치면 차단이 우선합니다.'));
    };
    function edit() {
      tagDraft = { network: state.network, dnsSuffix: state.dnsSuffix, self: state.self, value: input.value, mode: newMode };
      delete errs[TAG_KEY]; errorRow?.remove();
      syncInput();
    }
    input.addEventListener('input', edit);
    input.addEventListener('keydown', (e) => {
      if (e.key === 'Enter' && !e.isComposing && !composing && !addBtn.disabled) {
        e.preventDefault();
        submitAdd();
      }
    });
    input.addEventListener('paste', (e) => {
      const value = e.clipboardData?.getData('text/plain');
      if (!value || !/[\r\n]/.test(value)) return;
      // A single-line input would silently join separate names into a different valid tag.
      e.preventDefault();
      input.setRangeText(value.replace(/[\r\n]+/g, ' '), input.selectionStart, input.selectionEnd, 'end');
      edit();
    });
    input.addEventListener('compositionstart', () => { composing = true; });
    input.addEventListener('compositionend', () => { composing = false; });
    input.addEventListener('blur', () => { composing = false; });
    syncInput();

    const addRow = h('div', { class: 'peer-tag-controls' }, [
      input, addMode, addBtn,
      h('div', { class: 'peer-tag-hint' }, [
        feedback,
        h('span', { class: 'tnum', text: t('등록 {n}/32', { n: registry.tags.length + registry.blockedTags.length }) }),
      ]),
    ]);

    const readOnly = pending || state.other || !state.ready;
    const tagRows = entries.map(({ tag, mode }) => {
      const tagCount = state.ready && !state.other
        ? state.tagGroups.reduce((n, g) => n + (g.tags.includes(tag) ? g.count : 0), 0) : null;
      const id = 'peer-tag-rule-' + tag.slice(4);
      const enabled = !inactive.includes(tag);
      const toggle = TD.switchBtn(enabled, t('{tag} 사용', { tag }), (on) => {
        const inactiveTags = on ? inactive.filter((x) => x !== tag) : [...inactive, tag];
        changePeerTags(state, { ...saved, inactiveTags }, { focusSelector: '#' + toggle.id });
      }, { id: id + '-enabled', disabled: readOnly });
      toggle.classList.add('peer-tag-enabled');
      toggle.dataset.tip = t('태그를 삭제하지 않고 이 규칙만 켜거나 끕니다.');
      toggle.setAttribute('aria-describedby', 'peer-tag-status');
      const modeSeg = ruleMode(t('{tag} 규칙', { tag }), mode, (nextMode) => {
        if (nextMode === mode) return;
        const next = {
          ...saved,
          tags: nextMode === 'allow' ? [...saved.tags, tag] : saved.tags.filter((x) => x !== tag),
          blockedTags: nextMode === 'deny' ? [...saved.blockedTags, tag] : saved.blockedTags.filter((x) => x !== tag),
        };
        changePeerTags(state, next, { focusSelector: '#' + id + '-' + nextMode });
      }, readOnly, id);
      modeSeg.classList.add('peer-tag-mode');
      const removeTag = () => {
        const next = entries.length === 1 ? NO_TAGS : {
          ...saved,
          tags: saved.tags.filter((x) => x !== tag),
          blockedTags: saved.blockedTags.filter((x) => x !== tag),
          inactiveTags: inactive.filter((x) => x !== tag),
        };
        changePeerTags(state, next, { focusSelector: '#' + id + '-delete' });
      };
      const delBtn = h('button', {
        type: 'button', id: id + '-delete',
        class: 'btn ghost sm peer-tag-del',
        disabled: pending || state.other || (!state.ready && entries.length !== 1),
        text: t('삭제'),
        attrs: { 'data-tip': t('이 태그 규칙을 목록에서 삭제합니다.'), 'aria-label': t('{tag} 삭제', { tag }) },
        on: { click: removeTag },
      });
      return h('div', { class: 'kv peer-tag-row', data: { tag }, attrs: { role: 'listitem' } }, [
        toggle,
        h('span', { class: 'peer-tag-info' }, [
          h('span', { class: 'peer-tag-name', text: tag }),
          tagCount !== null ? h('span', { class: 'peer-tag-count tnum', text: t('{n}대', { n: tagCount }), attrs: { 'data-tip': t('일치하는 PC: {n}대', { n: tagCount }) } }) : null,
        ]),
        h('div', { class: 'peer-tag-actions' }, [modeSeg, delBtn]),
      ]);
    });

    const listEl = h('div', {
      class: 'dev-list peer-tag-list',
      id: 'peer-tag-list',
      attrs: { role: 'list', 'aria-label': t('등록된 태그') },
    }, tagRows.length ? tagRows : [
      h('p', { class: 'rule-empty', attrs: { role: 'listitem' }, text: t('태그를 하나씩 추가하고 각 스위치로 켜거나 끄세요.') }),
    ]);

    const clearBtn = (state.unavailable || state.other) ? actBtn(TAG_KEY, t('제한 해제'), () => changePeerTags(state, NO_TAGS), {
      id: 'clear-peer-tags', cls: 'sm',
    }) : null;
    return section([
      headRow,
      clearBtn ? h('div', { class: 'kv-warn', attrs: { role: 'status' } }, [
        TD.icon('warn', true),
        h('span', { class: 'grow', text: state.unavailable ? t('태그 제한 설정을 확인할 수 없습니다.')
          : state.restricted ? t('다른 테일넷의 제한이 저장되어 연결할 수 없습니다. 현재 테일넷의 태그로 바꾸거나 제한을 해제하세요.')
          : t('다른 테일넷의 제한이 저장되어 있습니다. 현재 테일넷에 태그를 추가하거나 제한을 해제하세요.') }),
        clearBtn,
      ]) : null,
      state.hasEntries ? h('p', { class: 'peer-tag-policy-note', text: t('태그 설정은 PC별 규칙을 바꾸지 않습니다. 신뢰한 PC도 태그 제한을 따르며 허용 태그가 있어도 수신 차단이 우선합니다.') }) : null,
      state.unavailable ? null : addRow,
      errorRow,
      state.unavailable ? null : listEl,
    ]);
  }

  function defaultInboundGroup(app, peers, tags) {
    const key = 'default-inbound', title = t('기본 수신 정책'), label = t('규칙이 없는 PC');
    const host = app.deviceAccess?.host;
    if (!host) return group(title, [unavailable(label, key)]);
    const policy = host.defaultInboundPolicy || 'allowAll';
    const control = TD.seg(title, [
      { value: 'allowAll', label: t('모두 허용') },
      { value: 'alwaysApprove', label: t('기본 매번 승인') },
      { value: 'allowlistOnly', label: t('선택 기기만 허용') },
    ], policy, (value) => {
      if (value === policy) return;
      act(key, async () => {
        const ended = await withProof(() => ctx.applyDefaultInbound(value));
        TD.toast(ended ? t('기본 수신 정책을 바꾸고 현재 연결을 끊었습니다') : t('기본 수신 정책을 바꿨습니다'), 'ok', { key: 'set:' + key });
      });
    });
    control.id = 'default-inbound-policy';
    control.classList.add('remember-policy');
    if (busy.has(key)) {
      control.setAttribute('aria-busy', 'true');
      for (const button of control.querySelectorAll('button')) button.disabled = true;
    }
    const help = policy === 'allowlistOnly' ? t('신뢰로 표시한 PC만 연결할 수 있습니다. 다른 PC는 승인 팝업 없이 바로 거절합니다.')
      : policy === 'alwaysApprove' ? t('무인 PIN과 24시간 인증 유지를 쓰지 않고 매번 승인을 받습니다. 신뢰로 표시한 PC만 예외입니다.')
        : t('승인 팝업 · 무인 PIN · 24시간 인증 유지로 연결할 수 있습니다. 차단하거나 항상 승인으로 바꾼 PC는 예외입니다.');
    const rows = [kv(label, help, control, null, key)];
    // 신뢰는 (테일넷, PC)에 묶임: 연결 중에는 지금 테일넷에 있는 PC의 신뢰만 셈
    if (policy === 'allowlistOnly' && !peers.some((x) => (!app.tailnet?.running || x.peer) && x.policy === 'trusted')) {
      rows.push(h('div', { class: 'kv-warn', id: 'no-trusted-warning', attrs: { role: 'status' } }, [
        TD.icon('warn', true),
        h('span', { class: 'grow', text: tags.restricted || tags.unavailable
          ? t('태그와 신뢰 조건을 모두 충족하는 PC가 확인되지 않아 모든 수신 연결이 차단됩니다.')
          : t('신뢰한 PC가 없어 들어오는 원격 연결이 모두 차단됩니다. 아래에서 PC를 하나 이상 신뢰로 바꾸세요.') }),
      ]));
    }
    return group(title, rows);
  }

  function knownPeers(app, tags) {
    if (tags.unavailable || (tags.restricted && (!tags.ready || tags.other))) return [];
    const tailnet = app.tailnet || {};
    const rules = new Map(ctx.peerRules(app).map((rule) => [rule.peerId, rule]));
    const locked = new Set(app.uiPreferences?.lockedPeerIds || []);
    const online = new Map((tailnet.peers || []).filter((x) => x.peerId !== tailnet.selfPeerId).map((x) => [x.peerId, x]));
    // Stored rules and locks describe a listed PC; they cannot bring a filtered one back.
    const ids = tags.restricted || !app.deviceAccess?.host ? [...online.keys()] : [...new Set([...online.keys(), ...rules.keys(), ...locked])];
    return ids.map((peerId) => {
      const peer = online.get(peerId), rule = rules.get(peerId);
      const policy = RULE_BADGE[rule?.policy] ? rule.policy : 'default';
      const viewOnlyOnly = !!rule?.viewOnlyOnly;
      return {
        peerId, peer, policy, viewOnlyOnly, locked: locked.has(peerId), ruled: policy !== 'default' || locked.has(peerId) || viewOnlyOnly,
        name: ctx.peerName(peerId, peer?.hostName || rule?.peerName) || TD.safeDisplay(peerId), ip: peer?.tailscaleIp || rule?.peerIp || '',
      };
    }).sort((a, b) => b.ruled - a.ruled || a.name.localeCompare(b.name) || (a.peerId < b.peerId ? -1 : 1));
  }

  function peerRow(app, item) {
    const { peerId, peer, name, ip, policy, viewOnlyOnly, locked } = item;
    const host = app.deviceAccess?.host;
    const key = 'peer-' + peerId, selectId = 'peer-policy-' + peerId;
    const pending = busy.has(key);
    const details = ipSub(ip, [!ctx.listKnown() ? t('상태를 알 수 없음') : !peer ? t('현재 테일넷에 없음') : peer.online ? null : t('오프라인'),
      policy === 'alwaysApprove' && host?.defaultInboundPolicy === 'allowlistOnly' ? t('선택 기기만 허용 중이라 차단됩니다') : null]);
    const pick = async (value) => {
      await act(key, async () => {
        const ended = await withProof(() => ctx.applyInbound(peerId, value));
        TD.toast(ctx.inboundNote(name, value, ended), 'ok', { key: 'set:' + key });
      });
      // 규칙이 생기면 줄이 위로 옮겨 감 — 방금 바꾼 줄이 화면에 계속 보이게
      document.getElementById(selectId)?.closest('.kv').scrollIntoView({ block: 'nearest' });
    };
    // 비활성 대신 aria-busy: 저장하는 동안에도 키보드 포커스를 잃지 않게
    const select = h('select', {
      class: 'field peer-policy', id: selectId, disabled: !host,
      attrs: { 'aria-label': t('{name} 수신 정책', { name }), 'aria-busy': pending ? 'true' : null },
      on: {
        change: (e) => {
          const value = e.target.value;
          if (busy.has(key) || value === policy) { e.target.value = policy; return; }
          pick(value);
        },
        // 닫힌 목록에서는 화살표 · 글자 키가 중간 값(신뢰 등)까지 바로 저장해 버림 → 목록을 열어 고르게 함
        keydown: (e) => {
          const moves = /^(Arrow(Up|Down|Left|Right)|Home|End|Page(Up|Down))$/.test(e.key) || (e.key.length === 1 && e.key !== ' ');
          if (!moves || e.altKey || e.ctrlKey || e.metaKey) return;
          e.preventDefault();
          try { e.target.showPicker(); } catch (_) { /* Space 나 Alt+↓ 로 열 수 있음 */ }
        },
      },
    }, INBOUND.map(({ value, label }) => {
      const option = h('option', { text: t(label) });
      option.value = value;
      // 테일넷에 없는 PC 는 주소를 확인할 수 없어 기본으로 되돌리기만 가능
      option.disabled = !peer && value !== 'default' && value !== policy;
      return option;
    }));
    select.value = policy;
    const toggleLock = () => act(key, async () => {
      await ctx.applyLocked(peerId, !locked);
      // 대기 중인 설정 저장이 실패해 되돌아가도 이전 잠금 상태가 되살아나 보이지 않게
      if (committedPrefs) {
        const rest = (committedPrefs.lockedPeerIds || []).filter((id) => id !== peerId);
        committedPrefs.lockedPeerIds = locked ? rest : rest.concat(peerId);
      }
    }, locked ? t('{name} 연결 잠금을 해제했습니다', { name }) : t('{name} 연결을 잠갔습니다', { name }));
    const toggleViewOnly = () => act(key, async () => {
      const ended = await withProof(() => ctx.applyViewOnly(peerId, !viewOnlyOnly));
      const msg = ended
        ? t('{name}에 보기 전용 제한을 적용하고 현재 연결을 끊었습니다', { name })
        : !viewOnlyOnly
          ? t('{name}에 보기 전용 제한을 적용했습니다', { name })
          : t('{name}의 보기 전용 제한을 해제했습니다', { name });
      TD.toast(msg, 'ok', { key: 'set:' + key });
    });
    const viewOnlyBtn = host ? TD.ib('input-off',
      viewOnlyOnly ? t('{name} 보기 전용 제한 해제', { name }) : t('{name} 보기 전용으로 제한', { name }),
      toggleViewOnly,
      {
        id: 'peer-viewonly-' + peerId,
        cls: 'peer-vo-btn',
        sm: true,
        pressed: viewOnlyOnly,
        disabled: pending,
        tip: t('보기 전용') + ' · ' + t('이 PC에서 들어오는 연결을 항상 보기 전용으로 제한합니다'),
      }) : null;
    const lockId = 'peer-lock-' + peerId;
    const lock = (locked || peer)
      ? TD.ib('connect-off',
        locked ? t('{name} 연결 잠금 해제', { name }) : t('{name} 연결 잠금', { name }),
        toggleLock,
        {
          id: lockId,
          cls: 'peer-lock-btn',
          sm: true,
          pressed: locked,
          disabled: pending,
          tip: locked
            ? t('잠금 해제') + ' · ' + t('내 PC에서 실수로 연결하지 않게 막습니다')
            : t('연결 잠금') + ' · ' + t('내 PC에서 실수로 연결하지 않게 막습니다'),
        })
      : h('span', { class: 'peer-act-slot', attrs: { 'aria-hidden': 'true' } });
    const tag = RULE_BADGE[policy];
    const row = h('div', { class: 'kv peer-row', data: { row: key }, attrs: { role: 'listitem' } }, [
      h('span', { class: 'lbl' }, [
        h('span', { class: 'peer-name' }, [
          h('span', { class: 'lbl-t ell', text: name, attrs: name.length > 14 ? { 'data-tip': name } : null }),
          tag ? TD.badge(t(tag[0]), tag[1]) : null,
          viewOnlyOnly ? TD.badge(t('보기 전용'), '') : null,
          locked ? TD.badge(t('연결 잠금'), 'warn') : null,
        ]),
        details,
      ]),
      h('span', { class: 'val' + (host ? '' : ' no-host') }, [select, viewOnlyBtn, lock].filter(Boolean)),
    ]);
    return [row, errRow(key)];
  }

  function peersGroup(app, all, tags) {
    const host = app.deviceAccess?.host;
    const ruled = all.filter((x) => x.ruled);
    const searchable = all.length >= SEARCH_FROM;
    const list = h('div', { class: 'dev-list', id: 'peer-list', attrs: { role: 'list', 'aria-label': t('PC별 접근 관리') } });
    // 검색은 이 목록만 다시 그림 — 입력 칸(한글 조합 · 커서)은 건드리지 않음
    const fill = () => {
      const q = searchable ? peerQuery.trim().toLowerCase() : '';
      const shown = (peerFilter === 'ruled' ? ruled : all).filter((x) => !q || [x.name, x.peer?.hostName, x.ip].join(' ').toLowerCase().includes(q));
      list.replaceChildren(...(shown.length ? shown.flatMap((x) => peerRow(app, x)).filter(Boolean)
        : [h('p', { class: 'rule-empty', text: q ? t('검색 결과 없음') : all.length ? t('규칙이 설정된 PC가 없습니다.')
          : tags.unavailable ? t('태그 제한 설정을 확인할 수 없습니다.')
          : tags.restricted && tags.other ? t('현재 테일넷을 다시 확인하세요.')
          : tags.restricted ? tags.ready ? t('일치하는 PC가 없습니다') : t('태그를 확인할 때까지 PC 목록을 숨깁니다')
          : ctx.listKnown() ? t('테일넷에 다른 PC가 없습니다.') : t('Tailscale이 꺼져 있거나 응답하지 않아 PC 목록을 알 수 없습니다.') })]));
    };
    const filter = TD.seg(t('PC 목록 필터'), [
      { value: 'all', label: t('전체 ({n})', { n: all.length }) },
      { value: 'ruled', label: t('규칙 설정됨 ({n})', { n: ruled.length }) },
    ], peerFilter, (value) => { peerFilter = value; render(); });
    filter.id = 'peer-filter';
    for (const button of filter.querySelectorAll('button')) button.id = 'peer-filter-' + button.dataset.v;
    const search = searchable ? h('input', {
      type: 'search', class: 'field', id: 'peer-search',
      attrs: { placeholder: t('PC 검색'), 'aria-label': t('PC 검색'), autocomplete: 'off', spellcheck: 'false' },
      on: {
        input: (e) => { peerQuery = e.target.value; fill(); },
        compositionstart: () => { composing = true; },
        compositionend: () => { composing = false; },
        blur: () => { composing = false; },
      },
    }) : null;
    if (search) search.value = peerQuery;
    fill();
    const el = group(t('PC별 접근 관리'), [
      // 서비스 응답이 없으면 "규칙 없음"이 아니라 확인할 수 없는 상태
      host ? [] : [unavailable(t('수신 규칙'), 'rule-none')],
      [h('div', { class: 'dev-bar' }, [filter, search]), list],
    ]);
    el.id = 'peer-rules';
    return el;
  }

  /* 24시간 인증 유지: 이 PC 에 들어올 수 있는 기기(철회) 와 이 PC 가 인증을 유지하는 연결(유지 해제) */
  function rememberedGroup(app, tags) {
    const host = app.deviceAccess?.host;
    const devices = activeRememberedDevices(app);
    const local = (app.deviceAccess?.remembered || []).filter((item) => item.expiresAtUnix * 1000 > Date.now());
    const revokeRows = devices.map((item) => {
      const key = 'revoke-' + item.id, name = TD.safeDisplay(item.peerName || item.peerIp);
      return kv(name, null, actBtn(key, t('철회'), () => act(key, async () => {
        app.deviceAccess.host = await withProof(() => ipc.revokeRememberedDevice(item.id));
        ctx.onAccessMutated?.();
        ctx.onChange();
      }, t('24시간 인증 유지를 철회했습니다.')), { cls: 'danger', aria: t('{name}의 24시간 인증 유지 철회', { name }) }),
      ipSub(item.peerIp, [TD.deviceScope(item.viewOnly), TD.deviceTime(item.expiresAtUnix)]), key);
    });
    const forgetRows = local.map((item) => {
      const key = 'forget-' + item.id, name = TD.safeDisplay(item.peerName || item.peerId);
      const detail = ctx.needsAuthentication?.(item) ? t(TD.i18n.CODES['auth.rememberExpired'])
        : TD.deviceScope(item.viewOnly) + ' · ' + TD.deviceTime(item.expiresAtUnix);
      return kv(name, null, actBtn(key, t('유지 해제'), () => act(key, async () => {
        await ipc.forgetDevice(item.id);
        ctx.onAccessMutated?.();
        app.deviceAccess.remembered = app.deviceAccess.remembered.filter((other) => other.id !== item.id);
        ctx.onChange();
      }, t('이 PC의 24시간 인증 유지를 해제했습니다.')), { aria: t('{name}의 24시간 인증 유지 해제', { name }) }), detail, key);
    });
    const list = (id, rows) => h('div', { class: 'dev-list', id }, rows.flat());
    const title = t('24시간 인증 유지 기기');
    const el = group(title, [
      host ? [] : [unavailable(title, 'remembered-none')],
      (tags.restricted || tags.unavailable) && (devices.length || local.length)
        ? h('p', { class: 'note tag-grant-note', text: t('태그 제한으로 연결할 수 없는 기기도 여기에서 저장된 인증을 철회할 수 있습니다.') }) : null,
      devices.length ? [list('remembered-list', revokeRows)] : [],
      local.length ? [h('h5', { class: 'set-sub', text: t('이 PC가 인증을 유지하는 연결') }), list('local-remembered-list', forgetRows)] : [],
      host && !devices.length && !local.length ? [h('p', { class: 'rule-empty', text: t('24시간 인증 유지 중인 기기가 없습니다.') })] : [],
    ]);
    el.id = 'remembered-devices';
    if (devices.length) {
      const key = 'revoke-all-remembered';
      el.querySelector('.set-gh').replaceWith(h('div', { class: 'set-ghrow' }, [
        h('h4', { class: 'set-gh', text: title }),
        actBtn(key, t('전체 철회'), () => act(key, () => revokeAllRememberedDevices(app), t('모든 기기의 24시간 인증 유지를 철회했습니다.')),
          { id: 'btn-revoke-all-remembered', cls: 'danger', aria: t('24시간 인증 유지 기기 전체 철회') }),
      ]));
      el.querySelector('.set-card').prepend(...[errRow(key)].filter(Boolean));
    }
    return el;
  }

  function devicesPanel(app) {
    const tags = tagState(app), peers = knownPeers(app, tags);
    return [peerTagGroup(tags), defaultInboundGroup(app, peers, tags), peersGroup(app, peers, tags), rememberedGroup(app, tags)];
  }

  /* ---------- 원격 수신 보안 (v1.3 자동 해제 · 자동 잠금 · 고스트 포인터 · 오프라인 2FA OTP · 1회용 코드) ---------- */
  function pad2(n) { return String(Math.max(0, Math.floor(n))).padStart(2, '0'); }
  function formatDisarmCountdown(untilUnix) {
    if (!Number.isFinite(untilUnix)) return '';
    const rem = Math.max(0, Math.floor(untilUnix - Date.now() / 1000));
    if (rem <= 0) return '';
    const hrs = Math.floor(rem / 3600);
    const mins = Math.floor((rem % 3600) / 60);
    const secs = rem % 60;
    return `${pad2(hrs)}:${pad2(mins)}:${pad2(secs)}`;
  }
  function computeDisarmUnix(preset) {
    const nowSec = Math.floor(Date.now() / 1000);
    if (preset === '1h') return nowSec + 3600;
    if (preset === '4h') return nowSec + 4 * 3600;
    if (preset === 'midnight') {
      const d = new Date();
      d.setHours(24, 0, 0, 0);
      return Math.floor(d.getTime() / 1000);
    }
    return null;
  }
  function disarmPresetOf(untilUnix) {
    if (!Number.isFinite(untilUnix)) return 'always';
    const rem = untilUnix - Math.floor(Date.now() / 1000);
    if (rem <= 0) return 'always';
    const d = new Date();
    d.setHours(24, 0, 0, 0);
    const midUnix = Math.floor(d.getTime() / 1000);
    if (Math.abs(untilUnix - midUnix) <= 600) return 'midnight';
    if (rem <= 90 * 60) return '1h';
    return '4h';
  }
  // The time has passed, but remote access stays on until the connection ends.
  const timerOver = (host) => !!host?.enabled && Number.isFinite(host.hostDisarmAtUnix) && host.hostDisarmAtUnix * 1000 <= Date.now();
  function updateDisarmTicker() {
    clearInterval(disarmTickTimer);
    disarmTickTimer = 0;
    if (!dlg || cur !== 'host') return;
    const live = document.getElementById('set-disarm-live');
    if (!live) return;
    const until = Number(live.dataset.until);
    if (!Number.isFinite(until) || until * 1000 <= Date.now()) return;
    disarmTickTimer = setInterval(() => {
      const el = document.getElementById('set-disarm-live');
      if (!el || cur !== 'host') { clearInterval(disarmTickTimer); disarmTickTimer = 0; return; }
      const rem = formatDisarmCountdown(until);
      if (!rem) { clearInterval(disarmTickTimer); disarmTickTimer = 0; render(); return; }
      el.textContent = t('자동 해제까지 {time} 남음', { time: rem });
    }, 1000);
  }
  function pascalAuthMode(mode) {
    const k = String(mode || '').replace(/[\s_-]+/g, '').toLowerCase();
    if (k === 'totponly' || k === 'otponly') return 'TotpOnly';
    if (k === 'pinandtotp' || k === 'pinandotp' || k === 'pin+otp') return 'PinAndTotp';
    if (k === 'pinonly') return 'PinOnly';
    return null; // 모르는 방식: 화면에 그렇게 표시하고 저장하지 않음
  }
  function endAuthRead() {
    totpRead = codesRead = null;
    authState.busy = Object.assign({}, authState.busy, { otcList: false, totpRead: false });
  }
  function endSecRead() {
    secRead = null;
    secState.loading = false;
    secState.busy = Object.assign({}, secState.busy, { retry: false });
  }
  /* 읽지 못했거나 알아볼 수 없는 OTP 상태는 null. 꺼짐이나 예전 값으로 채우지 않음 */
  function knownTotp(host) {
    const status = host?.totpStatus;
    if (typeof status?.configured !== 'boolean') return null;
    return authState.totpFailed && authState.totpFailed.of === status ? null : status;
  }
  function hostAuthView(host) {
    const totp = hostUnread(ctx.getApp()) ? null : knownTotp(host);
    return {
      unattendedMode: totp ? pascalAuthMode(totp.mode) : null,
      pinConfigured: !!host?.unattendedPinConfigured,
      totpConfigured: totp ? totp.configured : null,
      totpError: totp ? '' : authState.totpFailed?.msg || '',
      doubt: hostUnread(ctx.getApp()) ? hostDoubt(ctx.getApp()) : '',
      settingsAccess: (!hostUnread(ctx.getApp()) && host?.settingsAccess) || null, // not the one of the app, while the service has its own
      codes: authState.codes,
      codesError: authState.codesError,
      codesChecking: !authState.codesLoaded,
      error: authState.error,
      busy: authState.busy,
    };
  }
  function setAuthBusy(part) { authState.busy = Object.assign({}, authState.busy, part); }
  function showHostAuth(app) {
    if (dlg && cur === 'host' && hostAuthCtrl) hostAuthCtrl.update(hostAuthView(app.host));
  }
  /* 변경의 응답은 그 전에 시작한 조회보다 새로움 → 늦게 온 조회 결과는 성공이든 실패든 버림 */
  function setTotp(app, status) {
    totpRead = null;
    setAuthBusy({ totpRead: false });
    if (app.host) app.host.totpStatus = status;
    authState.totpLoaded = !!dlg; // 닫힌 뒤에 온 답이면 다음에 열 때 다시 읽음
  }
  function dropCodesRead() {
    codesRead = null;
    setAuthBusy({ otcList: false });
  }
  function setCodes(app, codes) {
    dropCodesRead();
    authState.codes = codes;
    authState.codesError = '';
    authState.codesLoaded = !!dlg;
    if (app.host) app.host.oneTimeCodeCount = codes.length;
  }
  // 발급을 기다리는 사이 창이 닫혀 아무도 보지 못한 코드는 남겨 두지 않음
  async function revokeUnseen(id) {
    dropCodesRead();
    authState.codesLoaded = false; // 설정을 다시 열면 목록을 새로 읽음
    try {
      await ipc.revokeOneTimeCode(id);
      TD.toast(t('창이 닫혀 보여 주지 못한 1회용 코드를 폐기했습니다'), 'info', { key: 'set:otc' });
    } catch (e) {
      TD.toast(t('창이 닫혀 보여 주지 못한 1회용 코드가 아직 유효합니다. 코드 목록에서 폐기하세요. {error}', { error: ipc.errText(e) }), 'err',
        { key: 'set:otc', ms: 30000, action: { label: t('코드 목록 열기'), run: () => open('host') } });
    }
    dropCodesRead(); // a list that was asked for in between may still have the code
    if (dlg) readCodes(ctx.getApp());
  }
  // 두 조회는 따로 기다림. 한쪽이 끝내 답하지 않아도 다른 쪽은 보여 줌
  async function readTotp(app) {
    if (totpRead) return;
    const read = totpRead = {}, before = app.host?.totpStatus;
    setAuthBusy({ totpRead: true });
    showHostAuth(app);
    let status = null, msg = '';
    try { status = await ipc.getTotpStatus(); } catch (e) { msg = ipc.errText(e); }
    if (read !== totpRead) return;
    totpRead = null;
    setAuthBusy({ totpRead: false });
    const now = app.host?.totpStatus;
    // 기다리는 동안 이벤트로 새 값이 왔으면 그 값을 믿음
    if (now === before || typeof now?.configured !== 'boolean') {
      if (typeof status?.configured === 'boolean') {
        if (app.host) app.host.totpStatus = status;
        authState.totpFailed = null;
      } else authState.totpFailed = { msg: msg || t('2차 인증 OTP 상태를 불러오지 못했습니다'), of: now };
    }
    authState.totpLoaded = !!knownTotp(app.host);
    showHostAuth(app);
  }
  async function readCodes(app) {
    if (codesRead) return;
    const read = codesRead = {};
    setAuthBusy({ otcList: true });
    showHostAuth(app);
    let codes = null, msg = '';
    try { codes = (await ipc.listOneTimeCodes())?.codes; } catch (e) { msg = ipc.errText(e); }
    if (read !== codesRead) return;
    if (Array.isArray(codes)) setCodes(app, codes);
    else {
      dropCodesRead();
      authState.codesLoaded = false;
      authState.codesError = msg || t('1회용 접속 코드 목록을 불러오지 못했습니다');
    }
    showHostAuth(app);
  }
  function refreshCodesAfterElevation() {
    dropCodesRead();
    authState.codes = [];
    authState.codesLoaded = false;
    if (dlg && cur === 'host') void readCodes(ctx.getApp());
    refreshElevatedState();
  }
  function refreshTotpAfterElevation(e) {
    totpRead = null;
    setAuthBusy({ totpRead: false });
    authState.totpLoaded = false;
    const app = ctx.getApp();
    authState.totpFailed = { of: app.host?.totpStatus, msg: ipc.errText(e) };
    if (dlg && cur === 'host') void readTotp(app);
    refreshElevatedState();
  }
  function loadHostAuth(app) {
    if (!authState.totpLoaded || !knownTotp(app.host)) readTotp(app);
    if (!authState.codesLoaded) readCodes(app);
  }
  function buildHostAuthMount(appNow) {
    if (!TD.authModals) return missingModule('authModals', t('무인 인증 · 2차 인증'));
    const host = appNow.host || {};
    // 컨트롤러가 다시 그리기 사이에 살아남으므로, 핸들러는 처음 캡처한 스냅샷이 아니라 항상 최신 앱 상태를 봅니다.
    const app = { get host() { return (ctx.getApp() || appNow).host; } };
    const remoteControlled = () => {
      const hs = (ctx.getApp() || appNow).hostSession;
      return !!hs && hs.state !== 'disconnected' && !hs.privacyPaused;
    };
    if (hostAuthCtrl && hostAuthMount) {
      // v1.3.1: 같은 탭 재렌더에서는 섹션을 부수지 않고 제자리에서 갱신
      hostAuthCtrl.update(Object.assign(hostAuthView(host), { remoteControlled: remoteControlled() }));
      loadHostAuth(app);
      return hostAuthMount;
    }
    const mount = h('div', { class: 'host-auth-mount', id: 'host-auth-mount' });
    hostAuthMount = mount;
    const openSetup = async (reconfigure, requestedMode) => {
      const known = knownTotp(app.host);
      if (authState.busy.totp || !known) return; // 모르는 채로 등록하면 쓰던 키와 방식을 바꿔 버릴 수 있음
      const sheet = dlg;
      authState.busy = Object.assign({}, authState.busy, { totp: true });
      authState.error = '';
      hostAuthCtrl?.update({ busy: authState.busy, error: '' });
      let setup = null, failed = false;
      const fail = (e) => {
        failed = true;
        authState.error = ipc.errText(e);
        TD.toast(authState.error, 'err', { key: 'set:totp' });
      };
      try {
        setup = await withProof(() => ipc.startTotpSetup());
      } catch (e) {
        fail(e);
      } finally {
        authState.busy = Object.assign({}, authState.busy, { totp: false });
        hostAuthCtrl?.update({ busy: authState.busy, error: authState.error });
      }
      if (failed || dlg !== sheet) return; // the key of a closed settings window is not shown
      // A new key does not change how others sign in. The first key asks for both, or for the OTP alone while
      // there is no PIN to ask for. Without a known current method, ask for both.
      const targetMode = () => {
        const now = knownTotp(app.host) || known;
        if (requestedMode) return requestedMode;
        const current = now.configured ? pascalAuthMode(now.mode) : null;
        if (current) return current;
        return !reconfigure && !now.configured && app.host.unattendedPinConfigured === false ? 'TotpOnly' : 'PinAndTotp';
      };
      let closed = false;
      try {
        TD.authModals.openTotpSetupDialog({
          secret: setup?.secretBase32,
          qrSvg: setup?.qrSvg,
          reconfigure: !!reconfigure,
          t,
          onConfirm: async ({ secret, code }) => {
            const status = await withProof(() => ipc.confirmTotpSetup(secret, code, targetMode()), () => closed, { reconcile: refreshTotpAfterElevation });
            setTotp(app, status);
            TD.toast(t('OTP 등록을 완료했습니다'), 'ok', { key: 'set:totp' });
            ctx.onChange();
            render();
          },
          onClose: (reason) => {
            closed = true;
            if (reason !== 'confirmed' && dlg && cur === 'host') render();
          },
        });
      } catch (e) {
        fail(e);
        render();
      }
    };
    hostAuthCtrl = TD.authModals.renderHostAuthSection({
      container: mount,
      t,
      state: Object.assign(hostAuthView(host), { remoteControlled: remoteControlled() }),
      actions: {
        onChangeProtection: async ({ expectedRevision, remote, local, strengthensLocal, turnsOn, fromService }) => {
          if (authState.busy.protection) return;
          // Both settings go out together. They were read from the service or from the app, and must not reach the other one.
          // The app compares it as well: here it is only the quicker answer.
          const sameHost = () => {
            readFirst();
            if ((app.host?.state?.[0] === 's') !== fromService) throw notRead();
          };
          const commitProtection = async (isClosed) => {
            authState.busy = Object.assign({}, authState.busy, { protection: true });
            authState.error = '';
            hostAuthCtrl?.update({ busy: authState.busy, error: '' });
            try {
              const res = await withProof(() => { sameHost(); return ipc.setSettingsProtection(expectedRevision, remote, local, fromService); }, isClosed, { check: sameHost });
              if (app.host && res && res.access) app.host.settingsAccess = res.access;
              TD.toast(t('설정 보호를 저장했습니다'), 'ok', { key: 'set:protect' });
              ctx.onHostMutated?.();
              ctx.onChange();
            } catch (e) {
              if (TD.i18n.code(ipc.rawErr(e)) === 'settings.revisionConflict') {
                const host = ctx.getApp()?.host, access = host?.settingsAccess;
                // An obsolete allowAll policy would skip the access check on reopen.
                // Keep the lease for close, and never discard a newer host event.
                if (access?.policy?.revision === expectedRevision && whose(access) === fromService) {
                  host.settingsAccess = { ...access, policy: null };
                  ctx.onHostMutated?.();
                }
              }
              authState.error = ipc.errText(e);
              TD.toast(authState.error, 'err', { key: 'set:protect' });
            } finally {
              authState.busy = Object.assign({}, authState.busy, { protection: false });
              render();
            }
          };
          // Invariant I7: prove current PIN/OTP before enabling/strengthening local auth. Without the window for it, nothing is saved.
          if (strengthensLocal) {
            const dialogs = TD.settingsAccess || await TD.needModule('settingsAccess').catch((e) => {
              authState.error = ipc.errText(e);
              TD.toast(authState.error, 'err', { key: 'set:protect' });
              return null;
            });
            if (!dialogs) { render(); return; }
            const f = dialogs.localFactors(local);
            const hostNow = (ctx.getApp() || appNow).host || {};
            // 백엔드는 잠금을 풀 때 보호를 낮추는 변경에 필요한 수단까지 모두 확인함
            const weaken = hostNow.settingsAccess?.weakenGate;
            const need = weaken?.state === 'authenticationRequired' ? weaken : {};
            const pause = shownPause();
            dialogs.openVerifyDialog({
              title: turnsOn ? t('설정 잠금 켜기') : t('잠금 해제 방법 변경'),
              reason: t('잠근 뒤에 풀 수 있는지 먼저 확인합니다.'),
              result: turnsOn ? '{what} 입력하면 설정 잠금이 켜집니다. Windows가 관리자 권한(UAC)을 물으면 승인하세요.' : '{what} 입력하면 잠금 해제 방법이 바뀝니다. Windows가 관리자 권한(UAC)을 물으면 승인하세요.',
              requirePin: f.pin || !!need.pin,
              requireTotp: f.totp || !!need.totp,
              remoteSession: false,
              hostUnix: hostNow.settingsAccess && hostNow.settingsAccess.hostUnix,
              fetchHostUnix: async () => {
                if (ipc && typeof ipc.getSettingsAccess === 'function') {
                  const fresh = await ipc.getSettingsAccess().catch(() => null);
                  if (fresh && fresh.hostUnix) {
                    const latestApp = ctx.getApp();
                    if (latestApp && latestApp.host) latestApp.host.settingsAccess = fresh;
                    return fresh.hostUnix;
                  }
                }
                if (ipc && typeof ipc.getAppState === 'function') {
                  const st = await ipc.getAppState().catch(() => null);
                  if (st?.host?.settingsAccess?.hostUnix) return st.host.settingsAccess.hostUnix;
                }
                return null;
              },
              allowRecovery: false,
              confirmLabel: t('확인 후 적용'),
              t,
              onSubmit: async ({ pin, otp, isClosed }) => {
                sameHost();
                try { await unlock(pin, otp, fromService, pause); }
                catch (e) {
                  if (!e.moved) throw e;
                  authState.error = ipc.errText(e);
                  TD.toast(authState.error, 'err', { key: 'set:protect' });
                  render();
                  return;
                }
                if (isClosed()) { await lockAgain(); return; }
                await commitProtection(isClosed);
              },
            });
            return;
          }
          await commitProtection();
        },
        onRetryProtection: async () => {
          if (authState.busy.protection) return;
          authState.busy = Object.assign({}, authState.busy, { protection: true });
          hostAuthCtrl?.update({ busy: authState.busy });
          try {
            await TD.needModule('settingsAccess');
            if ((await fetchAccess())?.policy) authState.error = '';
          } catch (e) {
            TD.toast(ipc.errText(e), 'err', { key: 'set:protect' });
          } finally {
            authState.busy = Object.assign({}, authState.busy, { protection: false });
            render();
          }
        },
        onModeChange: async (nextPascal) => {
          const known = knownTotp(app.host);
          if (!known || (nextPascal !== 'PinOnly' && !known.configured)) hostAuthCtrl?.update(hostAuthView(app.host));
          if (!known) return;
          if (nextPascal !== 'PinOnly' && !known.configured) {
            openSetup(false, nextPascal);
            return;
          }
          authState.busy = Object.assign({}, authState.busy, { mode: true });
          authState.error = '';
          hostAuthCtrl?.update({ busy: authState.busy, error: '' });
          try {
            const status = await withProof(() => ipc.setUnattendedAuthMode(nextPascal), undefined, { reconcile: refreshTotpAfterElevation });
            setTotp(app, status);
            TD.toast(t('무인 인증 방식을 변경했습니다'), 'ok', { key: 'set:authMode' });
            ctx.onChange();
          } catch (e) {
            authState.error = ipc.errText(e);
            TD.toast(authState.error, 'err', { key: 'set:authMode' });
          } finally {
            authState.busy = Object.assign({}, authState.busy, { mode: false });
            render();
          }
        },
        onOpenTotpSetup: (configured) => openSetup(configured === true, null),
        onRetryTotp: () => readTotp(app),
        onDisableTotp: async () => {
          authState.busy = Object.assign({}, authState.busy, { totp: true });
          authState.error = '';
          hostAuthCtrl?.update({ busy: authState.busy, error: '' });
          try {
            const status = await withProof(() => ipc.disableTotp(), undefined, { reconcile: refreshTotpAfterElevation });
            setTotp(app, status);
            TD.toast(t('2차 인증 OTP를 해제했습니다'), 'ok', { key: 'set:totp' });
            ctx.onChange();
          } catch (e) {
            authState.error = ipc.errText(e);
            TD.toast(authState.error, 'err', { key: 'set:totp' });
          } finally {
            authState.busy = Object.assign({}, authState.busy, { totp: false });
            render();
          }
        },
        onOpenOtcIssue: () => {
          let closed = false;
          TD.authModals.openOtcIssueDialog({
            t,
            onIssue: async ({ ttlSeconds, viewOnly }) => {
              let issued;
              try {
                issued = await withProof(() => ipc.issueOneTimeCode(ttlSeconds, viewOnly), () => closed, { reconcile: refreshCodesAfterElevation });
              } catch (e) {
                throw new Error(ipc.errText(e));
              }
              if (closed) { await revokeUnseen(issued.summary.id); return null; }
              dropCodesRead(); // 새 코드가 빠진 예전 목록일 수 있음
              const listed = await ipc.listOneTimeCodes().catch(() => null);
              if (closed) { await revokeUnseen(issued.summary.id); return null; }
              if (Array.isArray(listed?.codes)) setCodes(app, listed.codes);
              else {
                if (issued && issued.summary) authState.codes = [issued.summary].concat(authState.codes);
                if (app.host) app.host.oneTimeCodeCount = authState.codes.length;
              }
              ctx.onChange();
              render();
              return issued;
            },
            onClose: () => { closed = true; },
          });
        },
        onRetryOtc: () => readCodes(app),
        onRevokeOtc: async (id) => {
          authState.busy = Object.assign({}, authState.busy, { otcRevoke: String(id) });
          authState.error = '';
          hostAuthCtrl?.update({ busy: authState.busy, error: '' });
          try {
            const res = await withProof(() => ipc.revokeOneTimeCode(id), undefined, { reconcile: refreshCodesAfterElevation });
            if (Array.isArray(res?.codes)) setCodes(app, res.codes);
            else {
              dropCodesRead(); // 폐기한 코드가 남은 예전 목록일 수 있음
              authState.codes = authState.codes.filter((c) => String(c.id) !== String(id));
              if (app.host) app.host.oneTimeCodeCount = authState.codes.length;
            }
            TD.toast(t('1회용 접속 코드를 폐기했습니다'), 'ok', { key: 'set:otc' });
            ctx.onChange();
          } catch (e) {
            authState.error = ipc.errText(e);
            TD.toast(authState.error, 'err', { key: 'set:otc' });
          } finally {
            authState.busy = Object.assign({}, authState.busy, { otcRevoke: null });
            render();
          }
        },
      },
    });
    loadHostAuth(app);
    return mount;
  }

  // 이 값을 응답한 쪽이 시스템 서비스인지 — 로컬 인증 지원은 서비스만, 미지원(unsupported)은 구버전 서비스만 응답
  const accessFromService = (access) => access.localAuthSupported === true || access.gate?.state === 'unsupported';
  const whose = (access) => (access ? accessFromService(access) : null); // for the app: whose lock the window was opened for
  // Without an answer: who would give it now, the service (true) or the app (false)? null if nobody knows.
  function answersNow(app) {
    if (app?.service?.runningAsSystem || app?.service?.serviceRuns || app?.host?.connectionUnchecked) return true;
    if (app?.service?.serviceRuns === false) return false;
    return app?.host?.state?.[0] === 's' ? true : null;
  }
  // 같은 백엔드의 응답에 settingsAccess 가 생략된 때만 이미 아는 값을 유지 → 이벤트와 응답의 도착 순서와 무관하게 설정 보호 행을 유지
  // 명시적 null 은 그대로 두고, 서비스 ↔ 인앱이 바뀌었으면 null(모름)로 비움 → 다음에 설정을 열 때 새로 조회
  // (host-state-changed 이벤트는 항상 전체 상태이므로 그대로 교체)
  function keepSettingsAccess(next, prev, service) {
    if (!next || next.settingsAccess !== undefined || prev?.settingsAccess === undefined) return next;
    if (prev.settingsAccess === null) return Object.assign({}, next, { settingsAccess: null }); // 생략 응답이 이어져도 '모름' 유지
    const byService = next.state ? next.state[0] === 's' : !!service?.runningAsSystem; // the state says who answered
    const sameBackend = accessFromService(prev.settingsAccess) === byService;
    return Object.assign({}, next, { settingsAccess: sameBackend ? prev.settingsAccess : null });
  }

  /* 커맨드 응답은 그 뒤의 이벤트보다 늦게 올 수 있음. 연결을 아는지는 이벤트와 get_app_state 만 정함 */
  function adoptHostAnswer(next, prev, service) {
    return Object.assign({}, keepSettingsAccess(next, prev, service), {
      connectionUnchecked: prev?.connectionUnchecked, maybeConnected: prev?.maybeConnected,
    });
  }

  /* If newer news came between the request (withProof) and this answer, nobody knows which of them is older: keep what is
   * shown and read the state again. */
  const hostSetter = (app) => (hc) => {
    if (sentAt.get(hc) !== getHostRev()) { hostSyncNeeded = true; render(); void ctx.readHost(); return; }
    localHostRev += 1; ctx.onHostMutated?.();
    app.host = adoptHostAnswer(hc, app.host, app.service);
    ctx.onChange(); render();
  };
  /* Does the service host? A state that begins with "s" came from it, whatever its status says: that is another request,
   * and it can fail alone. Any other state proves nothing: until the first reading the app names its own options.
   * Only Windows can say that there is no service that runs (false). If it says nothing, there may be one. */
  const hostedByService = (app) => app.host?.state?.[0] === 's' || !!(app.service?.runningAsSystem || app.host?.connectionUnchecked) || app.service?.serviceRuns !== false;
  /* The service is there, but the app never read it and names its own options ("a"): none of them says what the service does.
   * An older service has no number for its state, but the "s" too. */
  const hostUnread = (app) => app?.host?.state?.[0] === 'a' && hostedByService(app);
  /* Is it known whether remote access is on? Not after a reading that failed when it should have shown what a change did, either. */
  const hostDoubt = (app) => (app?.host?.connectionUnchecked || app?.host?.hostUnclear ? 'unknown' : !hostUnread(app) ? '' : ctx.lookedInVain?.() ? 'unknown' : 'checking');
  const notRead = () => new Error(t('아직 확인하지 못했습니다 · 잠시 후 다시 시도하세요'));
  const readFirst = () => { if (hostUnread(ctx.getApp())) throw notRead(); }; // right before something is sent
  const doubtText = (app) => t(hostDoubt(app) === 'unknown' ? '확인할 수 없음' : '확인 중');
  const doubtBadge = (app) => TD.badge(doubtText(app), hostDoubt(app) === 'unknown' ? 'warn' : '');
  function hostPanel(app) {
    const host = app.host;
    const setHost = hostSetter(app);
    const modes = Array.isArray(host.authModes) ? host.authModes : ['hostApprovalPopup'].concat(host.unattendedPinConfigured ? ['unattendedPin'] : []);
    const pinOn = modes.includes('unattendedPin') || !!host.unattendedPinConfigured;
    const serviceSystem = hostedByService(app), unread = hostUnread(app);
    const uacOn = (host.allowUacControl ?? host.uacControlReady) === true;
    const tsState = host.tailscaleUnattended || 'unavailable';
    const tsEnabled = tsState === 'enabled' || tsState === 'enabledByPolicy';
    const preLoginOn = host.preLoginAccessEnabled === true;
    // 서비스를 읽지 못하는 동안에는 마지막 값이 맞는지 모름. 다시 읽히면 그때의 오류도 지움
    // (connectionUnchecked 는 서비스가 있을 때만 켜짐 → 상태 조회까지 실패해도 끄는 길은 남김)
    // Nothing is said about the rule of a host that was not read yet. Without a text the row is a plain one.
    const ruleText = unread ? null
      : unreadRule(host) ? t('규칙이 있지만 연결을 허용하는지 확인되지 않았습니다') + ' · ' + t('다른 PC가 연결하지 못할 수 있습니다')
      : host.enabled && !host.firewallRuleActive ? t('꺼져 있으면 다른 PC가 연결하지 못할 수 있습니다') : null;
    const preUnknown = !!(host.connectionUnchecked || host.preLoginUnclear || unread);
    if (preUnknown && errs.preLoginAccess) errs.preLoginAccess.unknown = true;
    else if (errs.preLoginAccess?.unknown) delete errs.preLoginAccess;
    const [preBadgeText, preBadgeTone, preSubText] = hostDoubt(app) === 'checking' && !host.preLoginUnclear
      ? [t('확인 중'), '', '']
      : preUnknown
      ? [t('확인할 수 없음'), 'warn', host.connectionUnchecked || unread ? t('서비스가 응답하지 않아 켜져 있는지 알 수 없습니다 · 응답하면 실제 상태를 표시합니다') : t(TD.i18n.CODES['prelogin.unclear'])]
      : !serviceSystem
      ? [t('서비스 필요'), 'warn', t('Windows 시스템 서비스(TailnetDeskSvc)가 설치·실행 중일 때만 사용할 수 있습니다')]
      : tsState === 'blockedByPolicy'
        ? [t('정책 차단'), 'err', t('Tailscale UnattendedMode가 조직 정책(never)으로 차단되어 있습니다')]
        : !pinOn
          ? [t('무인 PIN 필요'), 'warn', t('재부팅 후 로그인 전 접속을 켜려면 먼저 무인 PIN을 설정하세요')]
          : tsState === 'disabled'
            ? [t('Tailscale Unattended 꺼짐'), 'warn', t('Tailscale Unattended가 꺼져 있어 재부팅 후 로그인 전 연결이 열리지 않습니다 · 옆 버튼으로 바로 켤 수 있습니다')]
            : preLoginOn && tsEnabled
              ? [t('준비됨'), 'ok', t('준비됨 · 재부팅 후 Windows 로그인 화면에서도 무인 PIN으로 연결할 수 있습니다')]
              : preLoginOn
                ? [t('Tailscale 확인 필요'), 'warn', t('Tailscale 상태를 확인하지 못했습니다 · Tailscale이 설치·실행 중인지 확인하세요')]
                : [t('꺼짐'), '', t('켜면 관리자 확인(UAC) 1회로 재부팅 후 로그인 화면 접속을 자동 구성합니다')];
    const preSwitchDisabled = !serviceSystem || (tsState === 'blockedByPolicy' && !preLoginOn);
    const preSwitch = !preUnknown && !pinOn && !preLoginOn && !preSwitchDisabled
      ? TD.switchBtn(false, t('재부팅 후 로그인 전 원격 접속'), () => {
        TD.toast(t('재부팅 후 로그인 전 접속을 켜려면 먼저 무인 PIN을 설정하세요'), 'warn', { key: 'set:preLoginAccess' });
        pinDialog(setHost);
      }, { id: 'sw-preLoginAccess' })
      : switchRow('preLoginAccess', t('재부팅 후 로그인 전 원격 접속'), preLoginOn, ipc.setPreLoginAccess, {
        ok: (on) => (on ? t('로그인 전 원격 접속 켜짐') : t('로그인 전 원격 접속 꺼짐')),
        done: setHost,
        disabled: preSwitchDisabled, unknown: preUnknown,
      });
    const tsFixBtn = serviceSystem && tsState === 'disabled'
      ? actBtn('tailscaleUnattended', t('Tailscale 켜기'), () => act('tailscaleUnattended', async () => {
        const next = await withProof(() => ipc.enableTailscaleUnattended());
        if (next) setHost(next);
      }, t('Tailscale Unattended 켜짐')), { id: 'btn-enable-ts-unattended', aria: t('Tailscale Unattended 켜기') })
      : null;
    // v1.1: 원격에서 이 PC 모니터를 가리도록 허용 — 기본 꺼짐. 구버전 백엔드(필드 없음)는 설정값으로 대체
    const curtainOn = (host.allowHostCurtain ?? app.uiPreferences?.allowHostCurtain) === true;
    // v1.3: 원격 허용 자동 해제 · 연결 종료 시 자동 잠금 · 원격 포인터 표시 허용
    const disarmUntil = Number.isFinite(host.hostDisarmAtUnix) && host.hostDisarmAtUnix * 1000 > Date.now()
      ? host.hostDisarmAtUnix : null;
    const over = timerOver(host);
    const disarmPreset = over || unread ? null : disarmPresetOf(disarmUntil);
    const told = (hc, at, msg) => (onShow(hc, 'hostDisarmAtUnix', at) ? msg : '');
    const disarmSeg = TD.seg(t('원격 허용 자동 해제'), [
      { value: 'always', label: t('끄기') },
      { value: '1h', label: t('1시간') },
      { value: '4h', label: t('4시간') },
      { value: 'midnight', label: t('자정') },
    ], disarmPreset, (v) => {
      if (busy.has('disarmAt')) return;
      const target = computeDisarmUnix(v);
      act('disarmAt', async () => {
        const hc = await withProof(() => { readFirst(); return ipc.setHostDisarmAt(target); });
        if (hc) setHost(hc);
        return hc;
      }, (hc) => told(hc, target, target == null ? t('원격 허용 자동 해제를 껐습니다') : t('원격 허용 자동 해제를 설정했습니다')));
    });
    disarmSeg.id = 'host-disarm-seg';
    if (busy.has('disarmAt')) disarmSeg.setAttribute('aria-busy', 'true');
    if (busy.has('disarmAt') || unread) for (const b of disarmSeg.querySelectorAll('button')) b.disabled = true;
    const disarmExtendBtn = actBtn('disarmAt', t('+1시간'), () => act('disarmAt', async () => {
      const at = Math.max(Math.floor(Date.now() / 1000), disarmUntil || 0) + 3600;
      const hc = await withProof(() => { readFirst(); return ipc.setHostDisarmAt(at); });
      if (hc) setHost(hc);
      return [hc, at];
    }, ([hc, at]) => told(hc, at, t('자동 해제 시간을 1시간 연장했습니다'))), { id: 'btn-disarm-extend', disabled: unread || (!disarmUntil && !over) });
    const disarmControl = h('span', { class: 'acts2 disarm-ctrl' }, [disarmSeg, disarmExtendBtn]);
    const disarmLiveSub = disarmUntil && !unread
      ? h('small', { class: 'lbl-sub disarm-live mono', id: 'set-disarm-live', data: { until: String(disarmUntil) }, text: t('자동 해제까지 {time} 남음', { time: formatDisarmCountdown(disarmUntil) }) })
      : h('small', { class: 'lbl-sub', text: unread ? doubtText(app) : over ? t('이 연결이 끝나면 원격 허용이 꺼집니다.') : t('꺼짐') });
    const disarmRow = h('div', { class: 'kv', data: { row: 'disarmAt' } }, [
      h('span', { class: 'lbl' }, [
        h('span', { class: 'lbl-t', text: t('원격 허용 자동 해제'), attrs: { 'data-tip': t('설정한 시각이 되면 원격 허용을 자동으로 끕니다.'), tabindex: '0' } }),
        disarmLiveSub,
      ]),
      h('span', { class: 'val' }, [disarmControl]),
    ]);
    const autoLockOn = host.autoLockOnDisconnect === true;
    const ghostPointerOn = host.allowGhostPointer !== false;
    const preLoginTip = t('켜면 Windows를 다시 시작한 뒤 로그인 화면에서도 무인 PIN으로 바로 원격 접속할 수 있습니다.\n관리자 권한 확인(UAC) 1회로 서비스 전역 설정 · UAC 화면 제어 · Tailscale Unattended를 함께 구성합니다.')
      + (preSubText && '\n' + preSubText);
    const silent = notReceiving(app);
    const hostSwitch = switchRow('host', t('원격 허용'), host.enabled, ipc.setHostEnabled, { ok: (on) => (on ? t('원격 허용 켜짐') : t('원격 허용 꺼짐')), done: setHost, unknown: !!hostDoubt(app),
      but: silent?.short, leftover: (on) => on && !!notReceiving(ctx.getApp()) }); // no success to tell then
    return [
      group(t('연결 받기'), [
        (silent ? explained : (row) => row)(kv(t('원격 허용'), t('켜면 이 PC의 Tailscale IP(100.x)에서만 연결을 받습니다.\nLAN · 공인 IP에는 열리지 않습니다.'),
          hostDoubt(app) ? h('span', { class: 'acts2' }, [doubtBadge(app), hostSwitch]) : silent ? h('span', { class: 'acts2' }, [TD.badge(silent.short, 'warn'), hostSwitch]) : hostSwitch,
          hostDoubt(app) ? null : silent ? silent.reason + '\n' + silent.advice : !host.enabled && host.recovery?.enableHost ? t('이전 설정의 계정을 확인할 수 없습니다. 연결을 받으려면 다시 켜세요.')
            : !host.enabled && host.firewallRuleActive ? t('꺼짐 · 방화벽 규칙만 남아 있어 다른 PC가 연결할 수 없습니다. 원격 허용을 켜거나 규칙을 끄세요.') : null, 'host')),
        disarmRow,
        errRow('disarmAt'),
      ]),
      // PIN 바로 아래에 그 PIN을 쓰는 인증 방식(buildHostAuthMount)이 이어짐
      group(t('인증'), [
        // B2: 승인 팝업은 끌 수 없는 기본 인증 — 항상 켜짐(점 + 글자), 무인 PIN 은 추가 방식
        kv(t('연결 승인 팝업'),
          t('새 승인 요청은 이 PC에서 30초 안에 허용해야 합니다.')
            + (app.deviceAccess?.host?.enabled ? '\n' + t('승인 또는 무인 PIN 인증 뒤 기기별로 24시간 동안 인증을 유지할 수 있습니다.') : unread ? '' : pinOn ? '\n' + t('승인 팝업 + 무인 PIN') : '\n' + t('승인 팝업만')),
          TD.badge(t('항상 켜짐'), 'ok'), null),
        ...rememberRows(app),
        kv(t('무인 PIN'), t('이 PC 앞에 사람이 없어도 PIN으로 바로 연결하도록 허용합니다.\n숫자 6~12자리 · 반복/연속 숫자 금지 · 5회 실패 시 잠금.'),
          h('span', { class: 'acts2' }, unread ? [doubtBadge(app)] : pinOn
            ? [TD.badge(t('설정됨'), 'ok'), h('button', { class: 'btn sm', type: 'button', text: t('변경'), attrs: { 'aria-label': t('무인 PIN 변경') }, on: { click: () => pinDialog(setHost) } }), h('button', { class: 'btn sm danger', type: 'button', text: t('해제'), attrs: { 'aria-label': t('무인 PIN 해제') }, on: { click: async () => { const r = await guard(() => ipc.setUnattendedPin(false, null), t('무인 PIN 해제')); if (r) setHost(r); } } })]
            : [TD.badge(t('꺼짐'), ''), h('button', { class: 'btn sm', type: 'button', text: t('설정'), attrs: { 'aria-label': t('무인 PIN 설정') }, on: { click: () => pinDialog(setHost) } })]),
          !pinOn && host.recovery?.resetPin ? t('이전 PIN은 비활성화되었습니다. 무인 접속을 사용하려면 새 PIN을 설정하세요.') : null),
      ]),
      buildHostAuthMount(app),
      group(t('연결 중 권한'), [
        kv(t('원격 포인터 표시 허용'),
          t('원격 사용자가 화면에 3초간 포인터 위치를 표시하도록 허용합니다.') + '\n' + t('기본 켜짐 · 보기 전용 클릭 또는 Ctrl+Shift+클릭으로 3초 포인터 표시'),
          switchRow('allowGhostPointer', t('원격 포인터 표시 허용'), ghostPointerOn, (on) => ipc.setAllowGhostPointer(on), {
            ok: (on) => (on ? t('원격 포인터 표시 허용 켜짐') : t('원격 포인터 표시 허용 꺼짐')),
            done: setHost,
          }),
          null,
          'allowGhostPointer'),
        explained(kv(t('UAC 보안 화면 원격 제어'),
          t('켜면 원격 제어 중 관리자 권한 확인(UAC) 화면을 그대로 보고 조작할 수 있습니다.\n끄면 UAC 화면이 열릴 때 화면을 가리고 입력을 멈춥니다. 보기 전용 · 클립보드 · 파일 전송은 항상 차단됩니다.'),
          switchRow('allowUacControl', t('UAC 보안 화면 원격 제어'), uacOn, (on, state, asks) => ipc.setAllowUacControl(on, asks && state), {
            ok: (on) => (on ? t('UAC 보안 화면 원격 제어 켜짐') : t('UAC 보안 화면 원격 제어 꺼짐')),
            done: setHost,
            disabled: !serviceSystem,
          }),
          t('켜면 연결한 사람이 관리자 권한 확인(UAC) 창도 보고 승인할 수 있습니다')
            + (serviceSystem ? '' : '\n' + t('Windows 시스템 서비스(TailnetDeskSvc)가 설치·실행 중일 때만 사용할 수 있습니다')),
          'allowUacControl')),
        explained(kv(t('이 PC 모니터 가리기 허용'),
          t('켜면 원격 제어 중인 상대가 이 PC의 모니터를 검은 화면으로 가릴 수 있습니다.\n이 PC 앞에서는 Ctrl+Alt+Shift+Esc로 언제든 바로 해제할 수 있고, 연결이 끝나면 자동으로 풀립니다. 보기 전용 연결에서는 사용할 수 없습니다.'),
          switchRow('allowHostCurtain', t('이 PC 모니터 가리기 허용'), curtainOn, (on) => ipc.setAllowHostCurtain(on), {
            ok: (on) => (on ? t('이 PC 모니터 가리기 허용 켜짐') : t('이 PC 모니터 가리기 허용 꺼짐')),
            done: setHost,
          }),
          t('켜면 연결한 사람이 이 PC의 모니터를 검은 화면으로 가릴 수 있습니다 · 해제: Ctrl+Alt+Shift+Esc'),
          'allowHostCurtain')),
        kv(t('연결 종료 시 PC 자동 잠금'), t('원격 연결이 끊기면 Windows 화면을 자동으로 잠급니다.'),
          switchRow('autoLockOnDisconnect', t('연결 종료 시 PC 자동 잠금'), autoLockOn, (on) => ipc.setAutoLockOnDisconnect(on), {
            ok: (on) => (on ? t('연결 종료 시 PC 자동 잠금 켜짐') : t('연결 종료 시 PC 자동 잠금 꺼짐')),
            done: setHost,
          }),
          null,
          'autoLockOnDisconnect'),
      ]),
      group(t('파일 전송'), [recvDirRow(app)]),
      group(t('고급'), [
        explained(kv(t('재부팅 후 로그인 전 원격 접속'),
          preLoginTip,
          h('span', { class: 'acts2 prelogin-val' }, [TD.badge(preBadgeText, preBadgeTone, preSubText), tsFixBtn, preSwitch].filter(Boolean)),
          t('켜면 다시 시작한 뒤 아무도 로그인하지 않은 상태에서도 무인 PIN으로 연결할 수 있습니다'),
          'preLoginAccess')),
        errRow('tailscaleUnattended'),
        kv(t('수신 주소'), t('이 PC의 Tailscale 주소로 들어오는 연결만 받습니다.'), hostDoubt(app) ? doubtBadge(app) : !host.enabled
          ? TD.badge(t('꺼짐'), '') : silent ? TD.badge(silent.short, 'warn') : host.bindIp ? text(host.bindIp + ':' + host.port, true) : text(t('수신 주소 확인 중'))),
        (ruleText ? explained : (row) => row)(kv(t('방화벽 규칙'), t('Windows 방화벽에 "Tailscale 100.64.0.0/10 → TCP {port}" 규칙만 추가합니다.', { port: host.port }),
          // 원격 허용이 꺼진 채 규칙만 남은 경우에도 규칙을 끌 수 있게 (켜기는 원격 허용이 켜졌을 때만)
          switchRow('firewall', t('방화벽 규칙'), host.firewallRuleActive, (on) => ipc.setHostFirewall(on), { ok: (on) => (on ? t('방화벽 규칙 추가') : t('방화벽 규칙 제거')), done: setHost, disabled: !host.enabled && !host.firewallRuleActive,
            remove: unreadRule(host) ? t('규칙 제거') : null, note: t('규칙이 있지만 연결을 허용하는지 확인되지 않았습니다'), leftover: (on) => !on && unreadRule(ctx.getApp()?.host) }),
          ruleText, 'firewall')),
        kv(t('이 PC 보안 지문'), t('연결하는 쪽에 표시되는 이 PC의 TLS 인증서 SHA-256 지문입니다.'), host.hostFingerprintSha256
          ? TD.ib('copy', t('보안 지문 복사'), () => copy(host.hostFingerprintSha256, t('지문 복사')), { tip: t('지문 복사') })
          : TD.badge(t('없음'), ''),
        host.hostFingerprintSha256 ? h('code', { class: 'fp-hex' }, TD.fpGroups(host.hostFingerprintSha256).map((g) => h('span', { text: g }))) : null, 'fingerprint'),
      ]),
    ].filter(Boolean);
  }
  function pinDialog(setHost) {
    const noteId = 'pin-note';
    const mk = (label, af) => h('input', { class: 'field pin', type: 'password', attrs: { inputmode: 'numeric', autocomplete: 'new-password', maxlength: '12', 'aria-label': label, 'aria-describedby': noteId, 'data-autofocus': af ? '' : null } });
    const a = mk(t('새 PIN'), true), b = mk(t('PIN 확인'), false);
    const err = h('div', { class: 'err-msg', attrs: { 'aria-live': 'polite' } });
    const clearPin = () => { a.value = ''; b.value = ''; };
    let saving = false, closed = false;
    const saveBtn = h('button', { class: 'btn dlg primary', type: 'button', text: t('저장'), on: { click: () => save() } });
    const save = async () => {
      if (saving) return;
      err.textContent = '';
      if (!/^\d{6,12}$/.test(a.value)) { err.textContent = t('숫자 6~12자리로 입력하세요'); a.focus(); return; }
      if (a.value !== b.value) { err.textContent = t('PIN이 일치하지 않습니다'); b.focus(); return; }
      saving = true;
      saveBtn.disabled = true;
      saveBtn.setAttribute('aria-busy', 'true');
      const pin = a.value;
      clearPin();
      try { const r = await withProof(() => ipc.setUnattendedPin(true, pin), () => closed); d.close('saved'); TD.toast(t('무인 PIN 저장'), 'ok'); setHost(r); }
      catch (e) { err.textContent = ipc.errText(e).replace(/^invalid pin policy:\s*/, ''); }
      finally {
        saving = false;
        if (saveBtn.isConnected) { saveBtn.disabled = false; saveBtn.removeAttribute('aria-busy'); }
      }
    };
    [a, b].forEach((i) => i.addEventListener('keydown', (e) => { if (e.isComposing || e.keyCode === 229) return; if (e.key === 'Enter') save(); }));
    const d = TD.dialog({
      title: t('무인 PIN'), size: 'sm', onClose: () => { closed = true; clearPin(); },
      body: h('div', { class: 'dlg-b' }, [
        kv(t('새 PIN'), null, a), kv(t('PIN 확인'), null, b),
        h('p', { class: 'note', id: noteId, text: t('숫자 6~12자리입니다. 123456, 111111, 121212처럼 쉬운 번호는 쓸 수 없습니다. PIN은 원래 번호를 알 수 없는 형태로 저장됩니다.') }),
        err,
      ]),
      foot: h('div', { class: 'dlg-f' }, [
        h('button', { class: 'btn dlg ghost', type: 'button', text: t('취소'), on: { click: () => d.close('cancel') } }),
        saveBtn,
      ]),
    });
  }

  /* ---------- v1.3 보안 기록 6번째 탭 ---------- */
  // Intl.DateTimeFormat 생성은 비싸므로 로케일별로 4종을 한 번만 만들어 재사용 (행마다 새로 만들지 않음)
  const logFmtCache = { lang: null, fmtSameDay: null, fmtOtherDay: null, fmtDetailSameDay: null, fmtDetailOtherDay: null };
  function logFormatters() {
    const lang = TD.i18n.lang;
    if (logFmtCache.lang !== lang || !logFmtCache.fmtSameDay) {
      const hm = { hour: '2-digit', minute: '2-digit', hour12: false };
      const md = { month: '2-digit', day: '2-digit' };
      logFmtCache.lang = lang;
      logFmtCache.fmtSameDay = new Intl.DateTimeFormat(lang, hm);
      logFmtCache.fmtOtherDay = new Intl.DateTimeFormat(lang, Object.assign({}, md, hm));
      logFmtCache.fmtDetailSameDay = new Intl.DateTimeFormat(lang, Object.assign({ second: '2-digit' }, hm));
      logFmtCache.fmtDetailOtherDay = new Intl.DateTimeFormat(lang, Object.assign({ second: '2-digit' }, md, hm));
    }
    return logFmtCache;
  }
  function fmtLogTime(tsUnix, withSeconds) {
    if (!Number.isFinite(tsUnix)) return '';
    const d = new Date(tsUnix * 1000);
    const now = new Date();
    const sameDay = d.getFullYear() === now.getFullYear() && d.getMonth() === now.getMonth() && d.getDate() === now.getDate();
    const f = logFormatters();
    if (withSeconds) return (sameDay ? f.fmtDetailSameDay : f.fmtDetailOtherDay).format(d);
    return (sameDay ? f.fmtSameDay : f.fmtOtherDay).format(d);
  }
  function fmtDiagBytes(used, cap) {
    if (!Number.isFinite(used) || !Number.isFinite(cap) || cap <= 0) return '';
    const fmt = (b) => b >= 1024 ? (b / 1024).toFixed(b >= 10240 ? 0 : 1) + ' KB' : b + ' B';
    return fmt(used) + ' / ' + fmt(cap);
  }
  function mapSecurityEntry(entry) {
    const ev = String(entry?.event || '');
    const isAlert = entry?.bucket === 'alert';
    const tone = isAlert
      ? (/limit|timeout|cancel/i.test(ev) ? 'warn' : 'err')
      : /clear|tombstone/i.test(ev) ? 'warn'
        : /policy|totp|otc|oneTimeCode|pin|auth|viewOnly|disarm|lock|options|hevc|curtain|ghostPointer|preLogin|deviceRevoked|hostDisabled/i.test(ev) ? 'vio' : 'ok';
    const peerId = entry?.peerId || '';
    const peer = peerId ? ctx.peerName(peerId, entry?.peerName) : (entry?.peerName ? TD.safeDisplay(entry.peerName) : t('이 PC'));
    // 병합된 실패 기록은 마지막 발생 시각(lastSeenUnix)이 최신 시각
    const tsUnix = Number.isFinite(entry?.tsUnix) ? entry.tsUnix : 0;
    const lastSeenUnix = Number.isFinite(entry?.lastSeenUnix) ? entry.lastSeenUnix : tsUnix;
    const count = Number(entry?.count) > 1 ? Math.floor(Number(entry.count)) : 1;
    return {
      id: entry?.id,
      peer,
      peerId,
      ip: entry?.peerIp || '',
      event: ev,
      detail: entry?.detail || '',
      tsUnix,
      lastSeenUnix,
      time: fmtLogTime(lastSeenUnix || entry?.tsUnix),
      detailTime: fmtLogTime(lastSeenUnix || entry?.tsUnix, true),
      tone,
      count,
      dup: count > 1 ? '×' + count : '',
      blockable: Boolean(peerId),
    };
  }
  function mapDiagEntry(entry, idx) {
    const rawCode = String(entry?.rawCode || entry?.detail || entry?.code || '');
    const stage = String(entry?.stage || entry?.code || '');
    const source = String(entry?.source || entry?.category || '');
    const win32 = entry?.win32 != null ? '0x' + Number(entry.win32).toString(16).toUpperCase() : '';
    const countSuffix = Number(entry?.count) > 1 ? '×' + entry.count : '';
    const title = entry?.summary || stage || source || rawCode || '-';
    const sub = [source, win32, countSuffix].filter(Boolean).join(' · ');
    return {
      id: entry?.id || ((stage || source || 'diag') + '-' + (entry?.tsUnix || idx) + '-' + idx),
      title,
      sub,
      time: fmtLogTime(entry?.tsUnix),
      tone: /fail|err|trip|break|warn/i.test(stage + ' ' + rawCode) || entry?.win32 != null ? 'warn' : 'ok',
      code: rawCode || stage,
    };
  }
  function buildSecurityPanelState(appArg) {
    // 패널 컨트롤러가 재렌더 사이에 유지되므로, 핸들러가 넘긴 예전 스냅샷 대신 항상 최신 앱 상태로 계산
    const app = ctx.getApp() || appArg || {};
    const entries = Array.isArray(secState.entries) ? secState.entries : [];
    const access = entries.filter((e) => e && e.bucket !== 'alert').map(mapSecurityEntry);
    const alerts = entries.filter((e) => e && e.bucket === 'alert').map(mapSecurityEntry);
    const diag = secState.diagSummary || {};
    const diags = Array.isArray(diag.entries) ? diag.entries.map(mapDiagEntry) : [];
    const blockedPeers = ctx.peerRules(app)
      .filter((r) => r.policy === 'blocked')
      .map((r) => r.peerId);
    // 백엔드는 모르는 GPU 상태를 보내지 않음: 값이 없거나 실제로 지켜본 값이 아니면(maxFailures 0) 정상이 아니라 '알 수 없음'
    const measured = [diag.gpuBreaker, app.hardwareEncoder].find((gpu) => gpu?.maxFailures > 0);
    const gpuHealthy = measured?.gpuAllowed ?? null;
    // 지금 이 PC 에 연결 중인 원격 세션의 peerId — 차단 확인 창의 "즉시 종료" 경고에 사용
    const hs = app.hostSession;
    const activePeers = hs && hs.peerId && hs.state !== 'disconnected' ? [String(hs.peerId)] : [];
    return {
      tab: secState.tab,
      showIp: secState.showIp,
      viewMode: secState.viewMode,
      expandedId: secState.expandedId,
      access,
      alerts,
      diags,
      blockedPeers,
      activePeers,
      diagSizeLabel: fmtDiagBytes(diag.bytesUsed, diag.bytesCap),
      gpuHealthy,
      logStatus: secState.logError ? 'failed' : secState.logRead ? 'ready' : 'loading',
      diagStatus: secState.diagError ? 'failed' : secState.diagRead ? 'ready' : 'loading',
      logError: secState.logError,
      diagError: secState.diagError,
      error: secState.error,
      busy: secState.busy,
      version: versionOf(app),
    };
  }
  async function loadSecurityRecords(app, force) {
    if (secState.loading || (!force && secState.loaded)) return;
    const read = secRead = {};
    secState.loading = true;
    secState.error = secState.logError = secState.diagError = '';
    secState.busy = Object.assign({}, secState.busy, { retry: true });
    secCtrl?.update(buildSecurityPanelState(app));
    try {
      // 한쪽을 읽지 못해도 다른 쪽은 그대로 보여 줌
      const [logRes, diagRes] = await Promise.allSettled([ipc.getSecurityLog(), ipc.getDiagSummary()]);
      if (read !== secRead) return;
      if (read.cleared) { /* 비운 결과가 더 새로움 */ }
      else if (logRes.status === 'fulfilled') {
        secState.entries = Array.isArray(logRes.value?.entries) ? logRes.value.entries : [];
        secState.logRead = true;
      } else secState.logError = ipc.errText(logRes.reason);
      if (diagRes.status === 'fulfilled') {
        secState.diagSummary = diagRes.value || null;
        secState.diagRead = true;
      } else secState.diagError = ipc.errText(diagRes.reason);
      secState.loaded = !secState.logError && !secState.diagError;
    } catch (e) {
      if (read === secRead) secState.error = ipc.errText(e);
    } finally {
      const current = read === secRead;
      if (current) endSecRead();
      if (current && dlg && cur === 'security' && secCtrl) secCtrl.update(buildSecurityPanelState(app));
    }
  }
  async function refreshAfterLogClear() {
    // A read already in progress can contain entries the helper has since deleted.
    endSecRead();
    secState.loaded = secState.logRead = false;
    secState.entries = [];
    if (dlg && cur === 'security') await loadSecurityRecords(ctx.getApp(), true);
  }
  function securityPanel(app) {
    if (!TD.securityRecords) return [missingModule('securityRecords', t('보안 기록'))];
    const hostEl = h('div', { class: 'sr-mount', id: 'security-records-mount' });
    secCtrl = TD.securityRecords.renderPanel({
      container: hostEl,
      t,
      state: buildSecurityPanelState(app),
      actions: {
        isPeerActive: (peerId) => {
          const hs = ctx.getApp()?.hostSession;
          return Boolean(peerId && hs && hs.state !== 'disconnected' && String(hs.peerId) === String(peerId));
        },
        isConnectionUnchecked: () => Boolean(ctx.getApp()?.host?.connectionUnchecked),
        onTabChange: (tab) => { secState.tab = tab; },
        onToggleIp: (show) => { secState.showIp = show; },
        onViewModeChange: (mode) => { secState.viewMode = mode === 'timeline' ? 'timeline' : 'grouped'; },
        onToggleDiag: (id) => { secState.expandedId = id; },
        onRetry: () => loadSecurityRecords(app, true),
        onClear: async () => {
          const sheet = dlg;
          secState.busy = Object.assign({}, secState.busy, { clear: true });
          secState.error = '';
          secCtrl?.update(buildSecurityPanelState(app));
          try {
            const res = await withProof(() => ipc.clearSecurityLog(), undefined, { reconcile: null });
            if (dlg !== sheet) { await refreshAfterLogClear(); return; }
            secState.entries = Array.isArray(res?.entries) ? res.entries : [];
            secState.logRead = true;
            secState.logError = '';
            if (secRead) secRead.cleared = true; // 비우기 전에 보낸 조회에는 지운 기록이 들어 있음
            TD.toast(t('보안 기록을 비웠습니다'), 'ok', { key: 'set:secClear' });
          } catch (e) {
            const msg = ipc.errText(e);
            TD.toast(msg, 'err', { key: 'set:secClear' });
            if (unclear(e) || TD.i18n.code(ipc.rawErr(e)) === 'service.unavailable') await refreshAfterLogClear();
            if (dlg === sheet) secState.error = msg;
          } finally {
            secState.busy = Object.assign({}, secState.busy, { clear: false });
            if (dlg && cur === 'security' && secCtrl) secCtrl.update(buildSecurityPanelState(ctx.getApp()));
          }
        },
        onToggleBlock: async (entry, nextBlocked) => {
          const peerId = entry?.peerId;
          if (!peerId) return; // 그런 기록에는 버튼이 없음
          secState.busy = Object.assign({}, secState.busy, { blockPeer: peerId });
          secState.error = '';
          secCtrl?.update(buildSecurityPanelState(app));
          try {
            const nextPolicy = nextBlocked ? 'blocked' : 'default';
            const ended = await withProof(() => ctx.applyInbound(peerId, nextPolicy));
            TD.toast(ctx.inboundNote(entry.peer || peerId, nextPolicy, ended), 'ok', { key: 'set:peer-' + peerId });
          } catch (e) {
            secState.error = ipc.errText(e);
            TD.toast(secState.error, 'err', { key: 'set:peer-' + peerId });
          } finally {
            secState.busy = Object.assign({}, secState.busy, { blockPeer: null });
            if (dlg && cur === 'security' && secCtrl) secCtrl.update(buildSecurityPanelState(app));
          }
        },
        onLoadExport: async () => (await ipc.getDiagSummary())?.exportText,
        onExportSave: async (text, filename) => {
          const res = await ipc.exportDiagSummaryTxt(text); // exactly what the preview shows
          if (res?.cancelled) {
            TD.toast(t('진단 요약 저장이 취소되었습니다'), 'info', { key: 'set:diagExport' });
          } else {
            TD.toast(t('진단 요약을 저장했습니다 · {path}', { path: res?.savedPathLabel || filename }), 'ok', { key: 'set:diagExport' });
          }
        },
      },
    });
    if (!secState.loaded && !secState.loading) loadSecurityRecords(app, false);
    return [hostEl];
  }

  /* ---------- 시스템 · VDD ---------- */
  function systemPanel(app) {
    const s = app.service, v = app.virtualDisplay, enc = app.hardwareEncoder, setHost = hostSetter(app);
    const serviceSystem = hostedByService(app), unread = hostUnread(app);
    const uacOn = (app.host?.allowUacControl ?? app.host?.uacControlReady) === true;
    // v1.2 Plan A: 호스트 HEVC 광고 런타임 스위치 — 기본 꺼짐 (시스템 서비스 전용)
    const hevcOn = (app.host?.allowHevc ?? app.uiPreferences?.allowHevc) === true;
    const desk = { default: [t('사용자 데스크톱'), 'ok'], winlogon: [t('잠금 · 로그인'), 'warn'], screenSaver: [t('화면 보호기'), 'warn'] }[s && s.activeDesktop] || [t('알 수 없음'), ''];
    const service = {
      running: () => [TD.badge(t('실행 중'), 'ok', s?.runningAsSystem ? 'v' + s.version + ' · ' + s.pipeName : '')],
      checking: () => [TD.badge(t('확인 중'), '')],
      missing: () => [TD.badge(t('실행 중 아님'), 'warn'), t('멈췄거나 설치되지 않았습니다 · Windows 서비스 앱에서 시작하거나 TailnetDesk를 다시 설치하세요')],
      silent: () => [TD.badge(t('응답하지 않음'), 'warn'), t('잠시 뒤에도 같으면 Windows 서비스 앱에서 TailnetDeskSvc를 다시 시작하세요')],
      unknown: () => [TD.badge(t('확인할 수 없음'), 'warn')],
    }[serviceState(app)]();
    return [
      group(t('서비스'), [
        explained(kv('TailnetDeskSvc', t('재부팅 후 로그인 전 접속과 UAC 보안 화면 제어에 필요합니다.'), service[0], service[1], 'service')),
        kv(
          t('UAC 보안 화면 제어'),
          null,
          unread ? doubtBadge(app) : !serviceSystem ? TD.badge(t('서비스 필요'), 'warn') : uacOn ? TD.badge(t('활성'), 'ok') : TD.badge(t('꺼짐'), ''),
          !serviceSystem ? t('Windows 시스템 서비스(TailnetDeskSvc)가 필요합니다') : uacOn || unread ? null : t('설정 › 원격 수신 보안에서 켤 수 있습니다'),
          'uacControl'
        ),
        kv(t('현재 화면'), t('지금 이 PC의 모니터에 표시되는 화면의 종류입니다.'), TD.badge(desk[0], desk[1])),
        kv('Ctrl+Alt+Del', t('원격에서 SAS(Ctrl+Alt+Del)를 보내려면 설치 시 "SoftwareSASGeneration" 정책 옵션을 켜야 합니다.'), TD.badge(s && s.sasPolicyEnabled ? t('허용') : t('꺼짐'), s && s.sasPolicyEnabled ? 'ok' : '')),
      ]),
      group(t('화면 캡처'), [
        kv(t('하드웨어 인코더'), t('하드웨어 영상 인코더(H.264 / HEVC)를 사용합니다. 미지원 시 소프트웨어 방식으로 자동 전환합니다.'), (() => {
          const main = enc && enc.mfH264Available
            ? TD.badge(enc.preferredVendor || 'H.264', 'ok', 'Media Foundation H.264')
            : TD.badge(t('소프트웨어'), 'warn', (enc && enc.fallbackReason) || 'Dirty-Rect + zlib');
          if (enc && enc.autoRecovered === true) {
            return h('span', { class: 'acts2' }, [
              main,
              TD.badge(t('자동 복구됨'), 'ok', t('드라이버 또는 앱 업데이트 후 하드웨어 인코더가 자동으로 복구되었습니다')),
            ]);
          }
          return main;
        })()),
        kv(t('HEVC 하드웨어 인코딩 허용'),
          t('켜면 이 PC의 GPU가 지원할 때 HEVC(H.265)로 화면을 보낼 수 있습니다.\n끄면 지금 연결과 다음 연결 모두 H.264로 보냅니다.'),
          switchRow('allowHevc', t('HEVC 하드웨어 인코딩 허용'), hevcOn, (on) => ipc.setAllowHevc(on), {
            ok: (on) => (on ? t('HEVC 하드웨어 인코딩 켜짐') : t('HEVC 하드웨어 인코딩 꺼짐')),
            done: setHost,
            disabled: !serviceSystem,
          }),
          !serviceSystem
            ? t('Windows 시스템 서비스(TailnetDeskSvc)가 설치·실행 중일 때만 사용할 수 있습니다')
            : null,
          'allowHevc'),
        kv(t('상태 다시 확인'), null, h('button', { class: 'btn sm', type: 'button', attrs: { 'aria-label': t('시스템 상태 다시 확인') }, on: { click: refreshSystem } }, [TD.icon('retry', true), t('다시 확인')])),
      ]),
    ].concat(vddGroups(app));
  }

  /* ---------- §11.3 가상 모니터(VDD) — 실제 N / 가상 M / 드라이버 상태 분리 표시 ---------- */
  const VDD_STATES = { notInstalled: ['미설치', ''], ready: ['준비됨', 'ok'], restartRequired: ['재시작 필요', 'warn'], enumerationError: ['읽기 실패', 'err'] };
  function vddState(v) {
    if (!v) return 'notInstalled';
    if (VDD_STATES[v.driverState]) return v.driverState;
    return v.detected ? 'ready' : 'notInstalled'; // 구버전 백엔드(필드 없음)
  }
  /* The screens also change elsewhere: through a viewer, at the end of a connection, in Windows. So they are read again while
   * they are on show. A reading enumerates all screens and asks the driver, which can take a while: one after the other, with
   * a pause of 5 s. A monitor keeps its number, and a number is never given again while the app runs. */
  let vddLine = Promise.resolve(), vddRev = 0, vddFailed = false, vddTimer = 0, vddLooking = false, vddAgain = false;
  let vddOld = false; // the tab has just come into view: until the first answer the list may be old, and offers nothing
  const vddShown = () => !!dlg && cur === 'system' && !document.hidden;
  const VDD_CHANGE = /^vdd(Add|Install|Refresh|Rm\d)/;
  const vddBusy = () => [...busy].some((key) => VDD_CHANGE.test(key));
  // From here on only an answer that was asked for later counts.
  const outdateVdd = () => { vddOld = true; vddRev += 1; void lookVdd(); };
  document.addEventListener('visibilitychange', () => { if (vddShown()) { outdateVdd(); render(); } });
  // Nobody waits longer than 15 s, but the next reading only starts when the driver has answered this one.
  function readVdd() {
    let late = false, timer = 0, rev = vddRev;
    const unread = () => Object.assign(new Error('[td:vdd.enumerationError]'), { unread: true });
    const reading = vddLine.then(async () => {
      if (late) throw unread();
      rev = ++vddRev; // also when this answer changes nothing, the one before it is older
      return { v: await ipc.getVirtualDisplayStatus(), rev };
    });
    vddLine = reading.catch(() => {}).then(() => new Promise((next) => { setTimeout(next); })); // this answer is taken over first
    const limit = new Promise((_, reject) => { timer = setTimeout(() => { late = true; reject(unread()); }, 15000); });
    return Promise.race([reading, limit]).catch((error) => ({ v: null, rev, error })).finally(() => clearTimeout(timer));
  }
  function takeVdd(app, v, rev = vddRev) {
    if (vddOld && rev !== vddRev) return; // asked for before the tab came into view, which asks again
    vddRev += 1; // the answer to a reading that began before is older
    vddFailed = !v; vddOld = false;
    if (!v) return;
    app.virtualDisplay = v;
    for (const key of Object.keys(errs)) if (errs[key]?.unread) delete errs[key]; // it can be read again
  }
  function watchVdd() {
    if (!dlg || cur !== 'system') { clearTimeout(vddTimer); vddTimer = 0; vddAgain = false; return; }
    if (!vddTimer && !vddLooking) vddTimer = setTimeout(() => { vddTimer = 0; if (vddShown()) void lookVdd(); else watchVdd(); }, 5000);
  }
  async function lookVdd() {
    if (vddLooking) { vddAgain = true; return; }
    const app = ctx.getApp();
    if (!app || vddBusy()) { watchVdd(); return; } // a change reads at its end
    clearTimeout(vddTimer); vddTimer = 0;
    vddLooking = true; vddAgain = false;
    let { v, rev } = await readVdd();
    vddLooking = false;
    if (!vddAgain && app === ctx.getApp() && rev === vddRev && !vddBusy()) {
      // While Windows rearranges the screens they cannot be read for a moment. Only the second time in a row counts.
      if (v?.driverState === 'enumerationError' && vddState(app.virtualDisplay) === 'ready' && !vddFailed) v = null;
      const changed = vddFailed !== !v || (v && JSON.stringify(v) !== JSON.stringify(app.virtualDisplay));
      if (changed || vddOld) { takeVdd(app, v); if (changed) ctx.onChange(); render(); }
    }
    if (vddAgain) void lookVdd(); else watchVdd();
  }
  async function reloadVdd(app) {
    const { v, rev } = await readVdd();
    takeVdd(app, v, rev);
    ctx.onChange(); render();
  }
  /* The list can be older than the screens. Only what the user saw is removed. */
  async function removeVdd(app, id, seen) {
    const { v: now, rev } = await readVdd();
    if (!now || now.driverState === 'enumerationError') { takeVdd(app, null); throw Object.assign(new Error('[td:vdd.enumerationError]'), { unread: true }); }
    if (String(now.managedMonitorIds) !== String(seen)) {
      takeVdd(app, now, rev); ctx.onChange();
      TD.toast(t('가상 모니터 목록이 바뀌어 제거하지 않았습니다 · 새 목록에서 다시 선택하세요'), 'warn', { key: 'set:vddRm' });
      return false;
    }
    return changeVdd(app, () => ipc.removeVirtualMonitor(null, id), '[td:vdd.removeFailed]');
  }
  async function changeVdd(app, operation, failure) {
    vddRev += 1;
    try {
      const ok = await operation();
      if (!ok) throw new Error(failure);
      return ok;
    } finally { await reloadVdd(app); }
  }
  function vddGroups(app) {
    const v = app.virtualDisplay || {};
    const st = vddState(v);
    const [stLabel, stTone] = VDD_STATES[st];
    const managed = Array.isArray(v.managedMonitorIds) ? v.managedMonitorIds : [];
    const unread = st === 'enumerationError'; // the counts are 0 then, whatever is connected
    const physical = !unread && Number.isFinite(v.physicalCount) ? v.physicalCount : null;
    const virtual = Number.isFinite(v.virtualCount) ? v.virtualCount : managed.length;
    const codes = TD.i18n.CODES;
    const noAdd = managed.length >= 4 ? codes['vdd.limit'] : v.addUnavailableReason === 'busy' ? codes['vdd.busy'] : v.virtualDuplicated === true ? '이 PC가 화면을 복제하고 있어 가상 모니터를 추가할 수 없습니다 · Windows 디스플레이 설정에서 ‘확장’으로 바꾸세요' : managed.length && v.canRemove !== false ? codes['vdd.noFreeSlot']
      : '쓸 수 있는 가상 모니터가 없습니다 · Virtual Driver Control에서 화면 수를 늘려 주세요';
    const p = Object.assign({}, DEFAULT_PREFS, app.uiPreferences || {});
    const guide = v.installGuidanceUrl || v.installGuideUrl;
    const rows = [
      kv(t('모니터 구성'), t('이 PC에 연결된 실제 모니터와 가상 모니터(VDD) 수입니다.\n모니터가 없는(헤드리스) PC는 가상 모니터가 있어야 원격 화면이 생깁니다.'),
        h('span', { class: 'acts2 vdd-count' }, [
          TD.badge(physical == null ? t('실제 —') : t('실제 {n}', { n: physical }), physical === 0 ? 'warn' : ''),
          TD.badge(unread ? t('가상 —') : t('가상 {n}', { n: virtual }), virtual && !unread ? 'ok' : ''),
        ]), v.headlessDetected ? t('실제 모니터가 없습니다 · 가상 모니터가 필요합니다') : null),
      kv(t('가상 모니터 드라이버'), t('MIT 라이선스 MttVDD(Virtual Display Driver)를 씁니다.\n설치 파일은 고정 HTTPS 주소 · 크기 · SHA-256 · 코드 서명을 확인한 뒤 실행합니다.'),
        vddOld ? TD.badge(t('확인 중'), 'busy') : TD.badge(t(stLabel), stTone, v.driverName || 'MttVDD'),
        st === 'restartRequired' ? t('PC를 다시 시작하면 가상 모니터를 쓸 수 있습니다') : st === 'enumerationError' ? t('드라이버 상태를 읽지 못했습니다 · 다시 확인하거나 다시 설치하세요') : vddFailed ? t(codes['vdd.enumerationError']) : null, 'vddState'),
    ];
    if (st === 'notInstalled' || st === 'enumerationError') {
      if (installTimedOut) {
        rows.push(kv(t('MttVDD 설치'), null, actBtn('vddRefresh', t('상태 새로고침'), () => act('vddRefresh', async () => {
          const { v: status, rev, error } = await readVdd();
          if (!status) throw error || new Error('[td:vdd.enumerationError]');
          takeVdd(ctx.getApp(), status, rev);
          installTimedOut = false;
          ctx.onChange();
        }), { id: 'vdd-refresh', icon: 'sync' }), t(TD.i18n.CODES['vdd.installTimeout']), 'vddRefresh'));
      } else rows.push(kv(t('MttVDD 설치'), t('관리자 권한 확인(UAC) 창이 열립니다. 설치 후 다시 시작이 필요할 수 있습니다.'),
        h('span', { class: 'acts2' }, [
          actBtn('vddInstall', busy.has('vddInstall') ? t('설치 중…') : t('MttVDD 설치 시작'), () => act('vddInstall', async () => { const r = await ipc.installVirtualDisplay(); if (r) takeVdd(app, r); ctx.onChange();
            const state = vddState(r), restart = state === 'restartRequired', done = restart || state === 'ready';
            TD.toast(done ? t('가상 모니터 드라이버 설치 완료') + (restart ? ' · ' + t(TD.i18n.CODES['vdd.restartRequired']) : '') : t(TD.i18n.CODES['vdd.installUnverified']),
              state === 'ready' ? 'ok' : 'warn', { key: 'set:vddInstall', ms: state === 'ready' ? 0 : 9000 });
          }), { id: 'vdd-install', icon: 'download', cls: 'primary' }),
          guide ? TD.ib('copy', t('VDD 설치 안내 링크 복사'), () => copy(guide, t('설치 안내 링크 복사')), { tip: t('설치 안내 링크 복사') }) : null,
        ]), null, 'vddInstall'));
    }
    if (st === 'ready') {
      const told = (allowed, row) => allowed === false ? explained(row) : row; // the whole reason, not cut
      rows.push(told(v.canAdd, kv(t('관리 중인 가상 모니터 {n}개', { n: managed.length }), t('이 PC에 1920 × 1080 · 60Hz 가상 모니터를 하나 만듭니다.'),
        actBtn('vddAdd', t('가상 모니터 추가'), () => act('vddAdd', () => changeVdd(app, () => ipc.addVirtualMonitor(null, 1920, 1080, 60), '[td:vdd.addFailed]'), t('가상 모니터를 추가했습니다')), { id: 'vdd-add', icon: 'plus', disabled: v.canAdd === false || vddFailed || vddOld }),
        v.canAdd === false ? t(noAdd) : null, 'vddAdd')));
      managed.forEach((id) => {
        const key = 'vddRm' + id;
        rows.push(told(v.canRemove, kv(t('가상 모니터 #{id}', { id }), t('TailnetDesk가 만든 가상 모니터입니다.'),
          actBtn(key, t('제거'), () => act(key, () => removeVdd(app, id, managed), (done) => (done ? t('가상 모니터를 제거했습니다') : '')), { cls: 'danger', icon: 'trash', aria: t('가상 모니터 #{id} 제거', { id }), disabled: v.canRemove === false || vddFailed || vddOld }),
          v.canRemove === false ? t(codes['vdd.primaryMonitor']) : null, key)));
      });
    }
    const pol = (key, label, tip, field, sub) => kv(label, tip, optionSwitch(app, key, label, field), sub, key);
    return [
      group(t('가상 모니터'), rows),
      group(t('가상 모니터 정책'), [
        pol('vddAuto', t('화면이 없을 때 1개 자동 만들기'), t('드라이버가 준비된 상태에서 실제 모니터가 없으면, 인증이 끝난 연결에 1920 × 1080 · 60Hz 가상 모니터를 하나 켭니다.'), 'autoCreateVddOnHeadless'),
        pol('vddRemote', t('원격에서 가상 화면 추가/제거 허용'), t('연결한 PC가 뷰어에서 이 PC의 가상 모니터를 추가 · 제거할 수 있습니다.\nTailnetDesk가 만든 가상 모니터만 제거할 수 있습니다.'), 'allowRemoteVddControl'),
        pol('vddCleanup', t('연결 종료 시 임시 화면 자동 정리'), t('연결이 끝나면 그 연결 동안 만든 가상 모니터를 제거합니다.'), 'cleanupTempVddOnDisconnect'),
      ]),
    ];
  }

  /* ---------- §11.4 받은 파일 저장 위치 (절대 경로는 메인 설정에만 표시) ---------- */
  function recvDirRow(app) {
    const p = Object.assign({}, DEFAULT_PREFS, app.uiPreferences || {});
    const dir = typeof p.fileReceiveDir === 'string' && p.fileReceiveDir ? p.fileReceiveDir : null;
    const pending = busy.has('recvDir');
    const pickDir = () => act('recvDir', async () => {
      const cand = await ipc.pickFileReceiveDir();
      if (!cand) return null; // 취소 = 아무것도 바꾸지 않음
      const r = await ipc.setFileReceiveDir(cand);
      takeFolder(app, r);
      TD.toast(t('받은 파일 저장 위치를 바꿨습니다'), 'ok', { key: 'recv-dir' });
      return r;
    }).then(() => { const b = document.getElementById('recv-pick'); if (b) b.focus(); });
    const reset = () => act('recvDir', async () => {
      const r = await ipc.setFileReceiveDir(null);
      takeFolder(app, r);
      TD.toast(t('받은 파일 저장 위치를 기본값으로 되돌렸습니다'), 'ok', { key: 'recv-dir' });
      return r;
    }).then(() => { const b = document.getElementById('recv-pick'); if (b) b.focus(); });
    const openDir = () => ipc.openDownloadsFolder().catch((e) => { errs.recvDir = { msg: ipc.errText(e) }; render(); });
    const pathEl = dir
      ? h('span', { class: 'recv-path mono ell', text: dir, attrs: { 'data-tip': dir, tabindex: '0', 'aria-label': t('받은 파일 저장 위치 {path}', { path: dir }) } })
      : h('span', { class: 'recv-path' }, [TD.badge(t('기본값'), ''), h('span', { class: 'mono ell', text: t('다운로드\\TailnetDesk'), attrs: { 'data-tip': t('다운로드\\TailnetDesk') } })]);
    const row = h('div', { class: 'kv stack recv-dir', data: { row: 'recvDir' }, attrs: { 'aria-busy': pending ? 'true' : null } }, [
      lbl(t('받은 파일 저장 위치'),
        t('뷰어에서 가져온 파일은 선택한 로컬 폴더에 저장됩니다. Windows 서비스가 직접 받은 파일은 다운로드 폴더의 TailnetDesk에 저장됩니다.')
          + '\n' + t('진행 중인 전송은 원래 폴더에 저장됩니다')),
      h('div', { class: 'recv-line' }, [
        pathEl,
        h('span', { class: 'acts2 recv-acts' }, [
          actBtn('recvDir', t('폴더 선택…'), pickDir, { id: 'recv-pick', icon: 'folder' }),
          h('button', { class: 'btn sm', type: 'button', id: 'recv-open', text: t('열기'), attrs: { 'aria-label': t('받은 파일 폴더 열기') }, on: { click: openDir } }),
          h('button', { class: 'btn sm ghost', type: 'button', id: 'recv-reset', text: t('기본값 복원'), disabled: !dir || pending, on: { click: reset } }),
        ]),
      ]),
    ]);
    const er = errRow('recvDir');
    return er ? [row, er] : row;
  }
  async function refreshSystem() {
    const app = ctx.getApp(); if (!app) return;
    const hostBefore = app.host;
    const revBefore = getHostRev();
    const svcBefore = app.service;
    const svcRevBefore = getServiceRev();
    const [sRes, vRes, snapRes] = await Promise.allSettled([
      ipc.getServiceStatus(),
      readVdd(),
      ipc.getAppState(),
    ]);
    let failed = null;
    let appliedSvc = svcBefore;
    let expectedSvcRev = svcRevBefore;
    if (sRes.status === 'fulfilled') {
      if (getServiceRev() === svcRevBefore && app.service === svcBefore) {
        app.service = sRes.value;
        appliedSvc = sRes.value;
        localServiceRev += 1;
        ctx.onServiceMutated?.();
        expectedSvcRev = getServiceRev();
      }
    } else failed = sRes.reason;
    const vdd = vRes.value; // never fails
    if (vdd.rev === vddRev) takeVdd(app, vdd.v);
    if (vdd.error && !failed) failed = vdd.error;
    if (snapRes.status === 'rejected' && !failed) failed = snapRes.reason;
    let hostApplied = false;
    if (snapRes.status === 'fulfilled' && snapRes.value?.host && app.host) {
      if (
        getHostRev() === revBefore && app.host === hostBefore
        && getServiceRev() === expectedSvcRev && app.service === appliedSvc
      ) {
        if (snapRes.value.service) {
          app.service = snapRes.value.service;
          localServiceRev += 1;
          ctx.onServiceMutated?.();
        }
        app.host = keepSettingsAccess(snapRes.value.host, app.host, app.service); // as a whole: `state` belongs to the options it came with
        localHostRev += 1;
        ctx.onHostMutated?.();
        hostSyncNeeded = false;
        hostApplied = true;
      }
      if (snapRes.value.hardwareEncoder) app.hardwareEncoder = snapRes.value.hardwareEncoder;
    }
    if (!hostApplied) hostSyncNeeded = true;
    ctx.onChange();
    render();
    if (failed) TD.toast(ipc.errText(failed), 'err', { key: 'sys-refresh' });
    else TD.toast(t('상태 갱신'), 'ok', { key: 'sys-refresh' });
  }

  /* ---------- 화면 · 언어 ---------- */
  const DEFAULT_PREFS = {
    theme: 'system', closeToTray: true, defaultQuality: 'auto', showRemoteBanner: false, language: 'system', hiddenToolbarItems: TD.DEFAULT_HIDDEN, toolbarDefaultsV2: true, clipboardAutoSync: true, shareClipboardToViewer: true, autoCopySentFilePath: false, peerConnectPresets: {},
    toolbarClickOnly: false, monitorBarCollapsed: false, fileReceiveDir: null, peerAliases: {}, magneticSnap: true, autoCreateVddOnHeadless: false, allowRemoteVddControl: false, cleanupTempVddOnDisconnect: false, autoStartWithWindows: false, allowUacControl: true, allowHostCurtain: false, allowHevc: false, lockedPeerIds: [],
    minimizePowerSave: true,
    loupeShape: 'square', loupeSize: 'md', loupeZoom: 2.0,
    launcherFilter: { tier: 'all', onlineOnly: false, excludeLocked: false, viewOnlyOnly: false },
    dismissedKeyExpiries: {},
  };
  /* The preferences as the app sent them last. An event or an answer with a lower number is older, however late it comes. */
  let newestPrefs = null;
  function takePrefs(next) {
    if (next && !(next.revision < newestPrefs?.revision)) newestPrefs = next;
    return newestPrefs;
  }
  const committed = (next) => Object.assign({}, DEFAULT_PREFS, takePrefs(next));
  /* Only this answer tells the folder: an event leaves it out. Anything else in it can be older than what came meanwhile. */
  function takeFolder(app, saved) {
    if (!saved) return;
    newestPrefs = Object.assign({}, takePrefs(saved), { fileReceiveDir: saved.fileReceiveDir ?? null });
    if (queuedPrefs.length) committedPrefs = committed();
    app.uiPreferences = queuedPrefs.length ? mergedPrefs() : committed();
  }
  /* 설정 저장(낙관적 표시 · 단일 직렬 큐) — 실패한 필드만 되돌리고 그 행 아래 오류 + [다시 시도] */
  let prefsTail = Promise.resolve();
  let prefsApp = null, committedPrefs = null;
  const queuedPrefs = [];
  // Changed elsewhere while a change of this window was on its way. With the same number only the folder can be news.
  const newestCommitted = () => (newestPrefs && !(newestPrefs.revision < committedPrefs?.revision) ? committed() : committedPrefs);
  function mergedPrefs() {
    return Object.assign({}, committedPrefs || DEFAULT_PREFS, ...queuedPrefs.map((item) => item.patch));
  }
  // onError: 설정 창에 행이 없는 화면(PC 목록)이 실패를 직접 알릴 때
  // send: a setting with a command of its own. It waits in the same queue, so that no answer brings back an older file.
  function savePrefs(app, patch, key, onError, send) {
    if (!queuedPrefs.length || prefsApp !== app) {
      prefsApp = app;
      committedPrefs = Object.assign({}, DEFAULT_PREFS, app.uiPreferences || {});
    }
    const op = { patch: Object.assign({}, patch), key };
    const sheet = dlg; // the change may wait in the queue until this window is gone
    queuedPrefs.push(op);
    busy.add(key);
    delete errs[key];
    const optimistic = mergedPrefs();
    app.uiPreferences = optimistic;
    if (Object.hasOwn(op.patch, 'theme') && op.patch.theme) ipc.applyTheme(op.patch.theme);
    if (Object.hasOwn(op.patch, 'language') && op.patch.language) TD.i18n.setPref(op.patch.language, { user: true });
    render();
    const task = prefsTail.then(async () => {
      let payload = null;
      try {
        const r = await withProof(async () => {
          // Sent again after a proof: other settings may have changed meanwhile, so put this change on the newest file.
          if (payload) committedPrefs = committed(await ipc.getUiPreferences());
          else committedPrefs = newestCommitted();
          payload = Object.assign({}, DEFAULT_PREFS, committedPrefs || {}, op.patch);
          return send ? send() : ipc.updateUiPreferences(payload);
        }, () => dlg !== sheet);
        const idx = queuedPrefs.indexOf(op);
        if (idx >= 0) queuedPrefs.splice(idx, 1);
        committedPrefs = r ? committed(r) : payload;
        delete errs[key];
        const next = mergedPrefs();
        app.uiPreferences = next;
        ipc.applyTheme(next.theme);
        if (next.language && TD.i18n.pref !== next.language) TD.i18n.setPref(next.language);
      } catch (e) {
        const idx = queuedPrefs.indexOf(op);
        if (idx >= 0) queuedPrefs.splice(idx, 1);
        // The saved file could be read again. What waits in the queue belongs on top
        // of it, not on the defaults that were shown until now.
        const saved = await ipc.getUiPreferences().catch(() => null);
        committedPrefs = saved ? committed(saved) : newestCommitted();
        const next = mergedPrefs();
        app.uiPreferences = next;
        if (Object.hasOwn(op.patch, 'theme')) ipc.applyTheme(next.theme);
        if (Object.hasOwn(op.patch, 'language')) TD.i18n.setPref(next.language || 'system');
        if (onError) onError(e);
        else if (dlg !== sheet) TD.toast(ipc.errText(e), 'err', { key: 'set:' + key });
        else errs[key] = { msg: ipc.errText(e), retry: () => savePrefs(app, patch, key) };
      } finally {
        if (!queuedPrefs.some((item) => item.key === key)) busy.delete(key);
        if (!queuedPrefs.length) { prefsApp = null; committedPrefs = null; }
      }
      render();
      if (key === 'language') { const f = document.querySelector('#lang-radios [aria-checked="true"]'); if (f) f.focus(); }
    });
    prefsTail = task.catch(() => {});
    return task;
  }
  /* An option of remote access: shown as the host has it, not as the file of the app does, and changed on its own. */
  const optionSwitch = (app, key, label, field) => switchRow(key, label, app.host?.[field] === true, (on, state, asks) => ipc.setHostOption(field, on, asks && state), { done: hostSetter(app), disabled: !app.host });
  function prefSwitch(app, key, label, field, send) {
    const p = Object.assign({}, DEFAULT_PREFS, app.uiPreferences || {});
    const failed = send && ((e) => TD.toast(ipc.errText(e), 'err', { key: 'set:' + key }));
    const sw = TD.switchBtn(!!p[field], label, (on) => savePrefs(app, { [field]: on }, key, failed, send && (() => send(on))), { id: 'sw-' + key, disabled: busy.has(key) });
    if (busy.has(key)) sw.setAttribute('aria-busy', 'true');
    return sw;
  }
  function langLabel(v) {
    if (v === 'system') return t('시스템 ({lang})', { lang: TD.i18n.NAMES[TD.i18n.systemLang()] });
    return TD.i18n.NAMES[v]; // 언어 이름은 그 언어로 (번역하지 않음)
  }
  /* 5개 언어 카드 (role=radiogroup · ←→↑↓ 이동 · 고르면 즉시 전 창 적용) — v0.4: 균일 그리드 · 선택 = 오른쪽 i-check */
  function langGroup(value, onPick, disabled) {
    const g = h('div', { class: 'lang-grid', id: 'lang-radios', attrs: { role: 'radiogroup', 'aria-label': t('언어') } });
    LANGS.forEach((v) => {
      const on = v === value;
      g.append(h('button', {
        type: 'button', class: 'lang-opt', data: { v }, disabled,
        attrs: { role: 'radio', 'aria-checked': String(on), tabindex: on ? '0' : '-1', lang: v === 'system' ? null : v },
        on: {
          click: () => onPick(v),
          keydown: (e) => {
            const d = { ArrowRight: 1, ArrowDown: 1, ArrowLeft: -1, ArrowUp: -1 }[e.key];
            if (!d) return;
            e.preventDefault();
            const i = (LANGS.indexOf(v) + d + LANGS.length) % LANGS.length;
            onPick(LANGS[i]);
          },
        },
      }, [h('span', { class: 'ell', text: langLabel(v) }), h('span', { class: 'ico sm i-check lang-check', attrs: { 'aria-hidden': 'true' } })]));
    });
    return g;
  }
  function displayPanel(app) {
    const p = Object.assign({}, DEFAULT_PREFS, app.uiPreferences || {});
    const save = (patch, key) => savePrefs(app, patch, key);
    const sw = (key, label, field, send) => prefSwitch(app, key, label, field, send);
    const powerLabel = t('최소화 시 전송 줄이기');
    const powerSwitch = sw('minimize-power', powerLabel, 'minimizePowerSave');
    const powerHelp = h('small', { class: 'lbl-sub', id: 'minimize-power-help',
      text: t('한 연결의 모든 뷰어 창이 3초간 최소화되면 창을 하나라도 복원할 때까지 화면 전송을 최대 1fps로 제한합니다.') });
    powerSwitch.setAttribute('aria-describedby', powerHelp.id);
    const langRow = h('div', { class: 'kv stack', data: { row: 'language' } }, [
      lbl(t('언어'), t('"시스템"은 Windows 표시 언어를 따라갑니다.\n바꾸면 열린 모든 창에 바로 적용됩니다.')),
      langGroup(p.language || 'system', (v) => { if (v !== (p.language || 'system')) save({ language: v }, 'language'); }, busy.has('language')),
    ]);
    const langErr = errs.language ? kv('', null, null, null, 'language')[1] : null;
    const segControl = (label, options, value, key, onPick) => {
      const g = TD.seg(label, options, value, (v) => { if (!busy.has(key) && v !== value) onPick(v); });
      if (busy.has(key)) {
        g.setAttribute('aria-busy', 'true');
        for (const button of g.querySelectorAll('button')) button.disabled = true;
      }
      return g;
    };
    return [
      group(t('표시'), [
        langRow, langErr,
        kv(t('테마'), t('"시스템"은 Windows 밝게/어둡게 설정을 따라갑니다.'), segControl(t('테마'), [{ label: t('시스템'), value: 'system' }, { label: t('밝게'), value: 'light' }, { label: t('어둡게'), value: 'dark' }], p.theme, 'theme', (v) => save({ theme: v }, 'theme')), null, 'theme'),
        kv(t('기본 화질'), t('새 연결의 시작 화질입니다. 뷰어 툴바에서 언제든 바꿀 수 있습니다.'), segControl(t('기본 화질'), [{ label: t('자동'), value: 'auto' }, { label: t('선명'), value: 'sharpText' }, { label: t('균형'), value: 'balanced' }, { label: t('저대역'), value: 'lowBandwidth' }], p.defaultQuality, 'quality', (v) => save({ defaultQuality: v }, 'quality')), null, 'quality'),
        explained(kv(powerLabel, null, powerSwitch, powerHelp, 'minimize-power')),
      ]),
      group(t('4K 확대 렌즈'), [
        kv(t('렌즈 모양'), t('원격 화면에서 Alt를 누르거나 툴바 버튼으로 확대합니다. Alt+휠로 배율을 조절합니다.'),
          segControl(t('렌즈 모양'), [
            { label: t('사각'), value: 'square' },
            { label: t('둥근 사각'), value: 'rounded' },
            { label: t('원형'), value: 'circle' },
          ], p.loupeShape || 'square', 'loupeShape', (v) => save({ loupeShape: v }, 'loupeShape')), null, 'loupeShape'),
        kv(t('렌즈 크기'), t('원격 화면에서 Alt를 누르거나 툴바 버튼으로 확대합니다. Alt+휠로 배율을 조절합니다.'),
          segControl(t('렌즈 크기'), [
            { label: t('작게'), value: 'sm' },
            { label: t('보통'), value: 'md' },
            { label: t('크게'), value: 'lg' },
          ], p.loupeSize || 'md', 'loupeSize', (v) => save({ loupeSize: v }, 'loupeSize')), null, 'loupeSize'),
        kv(t('기본 배율'), t('원격 화면에서 Alt를 누르거나 툴바 버튼으로 확대합니다. Alt+휠로 배율을 조절합니다.'),
          segControl(t('기본 배율'), [
            { label: '1.5×', value: 1.5 },
            { label: '2.0×', value: 2.0 },
            { label: '3.0×', value: 3.0 },
            { label: '4.0×', value: 4.0 },
          ], Number(p.loupeZoom) || 2.0, 'loupeZoom', (v) => save({ loupeZoom: v }, 'loupeZoom')),
          null, 'loupeZoom'),
      ]),
      group(t('클립보드'), [
        kv(t('클립보드 자동 동기화'), t('원격 PC에 연결하면 텍스트 · 이미지 클립보드를 양방향으로 자동 동기화합니다.\n뷰어 툴바의 클립보드 버튼에서 연결마다 끌 수 있습니다.'), sw('clipAuto', t('클립보드 자동 동기화'), 'clipboardAutoSync'), null, 'clipAuto'),
        kv(t('보낸 파일 경로 자동 복사'), t('파일을 보내면 원격 PC의 저장 경로를 원격 클립보드에 자동으로 복사해 바로 붙여넣을 수 있습니다.\n뷰어 툴바의 클립보드 버튼에서도 켜고 끌 수 있습니다.'),
          sw('clipFilePath', t('보낸 파일 경로 자동 복사'), 'autoCopySentFilePath', ipc.setAutoCopySentFilePath), null, 'clipFilePath'),
        kv(t('원격 PC 클립보드 자동 공유'), t('이 PC가 원격 제어되는 동안 이 PC에서 복사한 내용을 연결한 PC로 자동으로 보냅니다.\n끄면 상대가 [가져오기]를 눌러도 보내지 않습니다.'), optionSwitch(app, 'clipShare', t('원격 PC 클립보드 자동 공유'), 'shareClipboardToViewer'), null, 'clipShare'),
      ]),
      group(t('트레이'), [
        kv(t('닫으면 트레이로'), t('창을 닫아도 원격 허용이 유지되도록 알림 영역에서 계속 실행합니다.'), sw('tray', t('닫으면 트레이로'), 'closeToTray'), null, 'tray'),
        kv(t('Windows 시작 시 자동 실행'), t('로그인하면 트레이에서 조용히 시작합니다'),
          sw('autoStart', t('Windows 시작 시 자동 실행'), 'autoStartWithWindows', ipc.setAutoStart), null, 'autoStart'),
        kv(t('원격 제어 중 표시'), t('이 PC가 원격 제어되는 동안 트레이 아이콘에 마우스를 올렸을 때와 메뉴에 "원격 제어 중 (PC 이름)"이 표시되고 메뉴에서 바로 끊을 수 있습니다.'), text(t('트레이 아이콘 · 메뉴'))),
      ]),
    ];
  }

  /* ---------- 정보 ---------- */
  const versionOf = (app) => (app && app.appVersion) || APP_VERSION;
  // 수동 업데이트 확인 상태 — 메모리 전용(localStorage 저장·자동 실행·nav-warn 배지 없음)
  let updateState = { status: 'idle', info: null, hint: false };
  let updateReqSeq = 0;
  let updateOpening = false;
  async function runUpdateCheck() {
    if (updateState.status === 'checking') return;
    const seq = ++updateReqSeq;
    const prev = { status: updateState.status, info: updateState.info };
    delete errs.updateOpen;
    updateState = { status: 'checking', info: prev.info, hint: false };
    render();
    try {
      const info = await ipc.checkForUpdate(TD.i18n.lang);
      if (seq !== updateReqSeq) return;
      if (info && info.status === 'updateAvailable' && typeof info.latestVersion === 'string' && info.latestVersion) {
        updateState = { status: 'updateAvailable', info, hint: false };
      } else if (info && info.status === 'upToDate') {
        updateState = { status: 'upToDate', info, hint: false };
      } else {
        updateState = { status: 'error', info: null, hint: false };
      }
    } catch (e) {
      if (seq !== updateReqSeq) return;
      const code = TD.i18n.code(ipc.rawErr(e));
      if (code === 'update.cooldown' || code === 'update.busy') {
        updateState = { status: prev.status, info: prev.info, hint: true };
      } else {
        updateState = { status: 'error', info: null, hint: false };
      }
    }
    render();
  }
  async function openUpdateDownload() {
    if (updateOpening) return;
    updateOpening = true;
    delete errs.updateOpen;
    render();
    try {
      await ipc.openUpdateDownloadPage(TD.i18n.lang);
    } catch (e) {
      errs.updateOpen = { msg: t('다운로드 페이지를 열지 못했습니다.') };
    } finally {
      updateOpening = false;
      render();
    }
  }
  function updateRows() {
    const st = updateState.status;
    const info = updateState.info;
    const checkBtn = (label, disabled) => h('button', {
      id: 'btn-check-update',
      class: 'btn sm',
      type: 'button',
      text: label,
      disabled: !!disabled,
      attrs: { 'aria-busy': disabled ? 'true' : null },
      on: disabled ? null : { click: runUpdateCheck },
    });
    let sub = null;
    let controls = [];
    if (st === 'idle') {
      sub = t('직접 확인할 때만 공식 사이트(shrimpdev.win)에 연결합니다.');
      controls = [checkBtn(t('업데이트 확인'), false)];
    } else if (st === 'checking') {
      sub = t('직접 확인할 때만 공식 사이트(shrimpdev.win)에 연결합니다.');
      controls = [TD.badge(t('확인 중'), 'busy'), checkBtn(t('업데이트 확인'), true)];
    } else if (st === 'upToDate') {
      controls = [TD.badge(t('최신 버전'), 'ok'), checkBtn(t('다시 확인'), false)];
    } else if (st === 'updateAvailable' && info) {
      controls = [
        TD.badge(t('v{ver} 사용 가능', { ver: info.latestVersion }), 'info'),
        h('button', {
          id: 'btn-open-update-download',
          class: 'btn sm primary',
          type: 'button',
          text: t('다운로드 열기'),
          disabled: updateOpening,
          attrs: { 'aria-busy': updateOpening ? 'true' : null },
          on: { click: openUpdateDownload },
        }),
        checkBtn(t('다시 확인'), false),
      ];
    } else {
      sub = t('공식 사이트에 연결하지 못했습니다. 네트워크 상태를 확인한 뒤 다시 시도해 주세요.');
      controls = [TD.badge(t('확인 실패'), 'warn'), checkBtn(t('다시 확인'), false)];
    }
    if (updateState.hint && st !== 'checking') {
      sub = t('잠시 후 다시 시도해 주세요.');
    }
    const rows = [
      kv(t('업데이트'), null, h('span', { class: 'acts2 update-val', attrs: { 'aria-live': 'polite' } }, controls), sub, 'update'),
    ];
    if (st === 'updateAvailable' && info) {
      const notes = Array.isArray(info.notes)
        ? info.notes.filter((s) => typeof s === 'string' && s.trim()).slice(0, 4)
        : [];
      const date = typeof info.date === 'string' && info.date.trim() ? info.date.trim() : '';
      if (date || notes.length) {
        rows.push(h('div', { class: 'update-notes', attrs: { 'aria-label': t('변경 내역') } }, [
          h('div', { class: 'update-notes-head' }, [
            h('strong', { text: 'v' + info.latestVersion }),
            date ? h('span', { class: 'update-notes-date', text: date }) : null,
          ]),
          notes.length ? h('ul', { class: 'update-notes-list' }, notes.map((line) => h('li', { text: line }))) : null,
        ]));
      }
    }
    const openErr = errRow('updateOpen');
    if (openErr) rows.push(openErr);
    return rows;
  }
  function aboutPanel(app) {
    const ver = versionOf(app);
    return [
      group(t('버전'), [
        kv('TailnetDesk', null, h('span', { class: 'ver-badge', text: 'v' + ver })),
        ...updateRows(),
        kv(t('코드 서명'), t('Windows 설치 파일 코드 서명은 SignPath Foundation의 무료 오픈소스 코드 서명 프로그램 지원을 받을 예정입니다.'), TD.badge(t('SignPath 예정'), '')),
      ]),
      group(t('라이선스'), [
        kv('GPL-3.0', null, text('GNU General Public License v3.0')),
        kv(t('보증'), t('이 프로그램은 관련 법률이 허용하는 범위에서 어떠한 보증도 없이 "있는 그대로" 제공됩니다(GPL-3.0 제15·16조).'), text(t('무보증 (NO WARRANTY)'))),
        kv(t('소스 코드'), SOURCE_URL, h('span', { class: 'acts2' }, [text('github.com/shrimpdev-win/tailnet-desk', true, SOURCE_URL), TD.ib('copy', t('소스 코드 주소 복사'), () => copy(SOURCE_URL, t('소스 주소 복사')), { tip: t('주소 복사') })])),
        kv(t('오픈소스 고지'), t('포함된 서드파티 구성요소의 라이선스는 설치 폴더의 THIRD_PARTY_NOTICES.md에 있습니다.'), text('THIRD_PARTY_NOTICES.md', true)),
      ]),
    ];
  }

  async function copy(textValue, msg) {
    try { await TD.ipc.copyText(textValue); TD.toast(msg, 'ok'); } catch (e) { TD.toast(t('클립보드에 쓸 수 없습니다'), 'err'); }
  }

  /* ---------- 시트 ---------- */
  let tabBar = null, panel = null, dlg = null, verEl = null;
  function renderNav() {
    if (!tabBar) return;
    const w = warnings(ctx.getApp());
    tabBar.setAttribute('aria-label', t('설정 분류'));
    for (const b of tabBar.querySelectorAll('button[role="tab"]')) {
      const on = b.dataset.tab === cur;
      const tab = TABS.find((x) => x.id === b.dataset.tab);
      b.querySelector('.ell').textContent = t(tab.label);
      b.setAttribute('aria-selected', String(on));
      b.tabIndex = on ? 0 : -1;
      const dot = b.querySelector('.nav-warn');
      dot.hidden = !w[b.dataset.tab];
      dot.setAttribute('aria-label', t('주의'));
      if (w[b.dataset.tab]) b.dataset.tip = w[b.dataset.tab]; else delete b.dataset.tip;
    }
    if (verEl) verEl.textContent = 'v' + versionOf(ctx.getApp());
  }
  /* 목록을 펼쳐 고르는 중이거나 한글을 조합하는 중이면 다시 그리기를 잠깐 미룸 (그리면 둘 다 끊김) */
  let heldTimer = 0;
  function held() {
    if (cur !== 'devices' || panel.getAttribute('aria-labelledby') !== 'tab-devices') return false;
    try { return composing || !!panel.querySelector('select:open'); } catch (e) { return false; } // :open 을 모르는 구버전 WebView2
  }
  function render() {
    if (!dlg || !panel || closing) return;
    clearTimeout(heldTimer);
    if (held()) { heldTimer = setTimeout(render, 200); return; }
    const app = ctx.getApp();
    shownState = app?.host?.state;
    // Invariant S8: auto-close an already-open settings sheet the instant access is revoked.
    // 'unavailable' only means the state could not be read just now (e.g. the host worker is slow). The service
    // refuses every change meanwhile, and the next readable snapshot closes the sheet if access is really gone.
    const liveGate = app?.host?.settingsAccess?.gate?.state;
    if (liveGate && liveGate !== 'allowed' && liveGate !== 'unsupported' && liveGate !== 'unavailable') {
      close('revoked');
      TD.toast(t('설정 접근 권한이 변경되어 설정창을 닫았습니다'), 'warn', { key: 'set:closed' });
      return;
    }
    renderNav();
    if (dlg.titleEl) dlg.titleEl.textContent = t('설정');
    const x = dlg.el.querySelector('.dlg-x'); if (x) { x.setAttribute('aria-label', t('설정 닫기')); x.dataset.tip = t('닫기 · Esc'); }
    const tabId = 'tab-' + cur;
    const same = panel.getAttribute('aria-labelledby') === tabId;
    const focusable = () => Array.from(panel.querySelectorAll('button, input, select, [tabindex="0"]'));
    const act = document.activeElement;
    const actId = act && panel.contains(act) ? act.id : null;
    const fi = same ? focusable().indexOf(act) : -1;
    panel.setAttribute('aria-labelledby', tabId);
    if (cur !== 'system' || same) watchVdd(); else outdateVdd();
    panel.classList.toggle('is-security', cur === 'security');
    // v1.3.1: 같은 탭을 다시 그릴 때는 보안 기록 패널을 부수지 않고 제자리에서 갱신합니다.
    // (스크롤 위치·열려 있는 PC 타임라인/진단 요약 모달·포커스가 앱 상태 이벤트마다 날아가던 문제)
    if (same && cur === 'security' && app && secCtrl && secCtrl.el && secCtrl.el.isConnected) {
      if (hostAuthCtrl) { hostAuthCtrl.destroy(); hostAuthCtrl = null; hostAuthMount = null; }
      secCtrl.update(buildSecurityPanelState(app));
      updateDisarmTicker();
      return;
    }
    if (secCtrl) { secCtrl.destroy(); secCtrl = null; }
    // 호스트 인증 섹션도 같은 호스트 탭 안에서는 컨트롤러를 유지하고 buildHostAuthMount 가 update() 로 갱신합니다.
    if (hostAuthCtrl && !(same && cur === 'host' && app && hostAuthMount)) {
      hostAuthCtrl.destroy(); hostAuthCtrl = null; hostAuthMount = null;
    }
    const make = { host: hostPanel, devices: devicesPanel, security: securityPanel, system: systemPanel, display: displayPanel, about: aboutPanel };
    const body = app ? make[cur](app) : [group(t('불러오는 중'), [kv(t('상태'), null, TD.badge(t('불러오는 중'), 'busy'))])];
    const top = panel.scrollTop;
    const sel = act && act.tagName === 'INPUT' && typeof act.selectionStart === 'number' ? [act.selectionStart, act.selectionEnd, act.selectionDirection || 'none'] : null;
    panel.replaceChildren(...body);
    panel.scrollTop = same ? top : 0;
    updateDisarmTicker();
    const byId = actId ? panel.querySelector('#' + CSS.escape(actId)) : null;
    if (byId && !byId.disabled) {
      byId.focus({ preventScroll: true });
      if (sel && byId.tagName === 'INPUT') { try { byId.setSelectionRange(sel[0], sel[1], sel[2]); } catch (_) {} }
    } else if (fi >= 0) { const f = focusable()[fi]; if (f && !f.disabled) f.focus({ preventScroll: true }); else panel.focus({ preventScroll: true }); }
  }
  let openSyncSeq = 0;
  let localHostRev = 0;
  let localServiceRev = 0;
  let hostSyncNeeded = false;
  const getHostRev = () => localHostRev + (ctx.getHostRevision ? ctx.getHostRevision() : 0);
  const getServiceRev = () => localServiceRev + (ctx.getServiceRevision ? ctx.getServiceRevision() : 0);
  async function syncServiceOnOpen(retryCount = 0) {
    const seq = ++openSyncSeq;
    const app = ctx.getApp();
    if (!app) return;
    try {
      const svcBefore = app.service;
      const svcRevBefore = getServiceRev();
      const svc = await ipc.getServiceStatus();
      if (!dlg || seq !== openSyncSeq || !svc) return;
      if (getServiceRev() !== svcRevBefore || app.service !== svcBefore) {
        // A newer service update landed while getServiceStatus was in flight:
        // discard the stale result and retry once so we never overwrite newer state.
        if (retryCount < 1) syncServiceOnOpen(retryCount + 1);
        return;
      }
      const prev = app.service;
      const changed = !prev
        || prev.runningAsSystem !== svc.runningAsSystem
        || prev.serviceRuns !== svc.serviceRuns
        || prev.activeDesktop !== svc.activeDesktop
        || prev.sasPolicyEnabled !== svc.sasPolicyEnabled;
      app.service = svc;
      localServiceRev += 1;
      ctx.onServiceMutated?.();
      if (changed) hostSyncNeeded = true;
      if (changed || hostSyncNeeded) {
        const hostBefore = app.host;
        const revBefore = getHostRev();
        const snapSvcBefore = app.service;
        const snapSvcRevBefore = getServiceRev();
        const snap = await ipc.getAppState().catch(() => null);
        if (!dlg || seq !== openSyncSeq) return;
        if (
          getHostRev() !== revBefore || app.host !== hostBefore
          || getServiceRev() !== snapSvcRevBefore || app.service !== snapSvcBefore
        ) {
          // A newer host/service event or user toggle landed while getAppState was in flight:
          // discard this stale snapshot and retry once so we never overwrite newer state.
          if (retryCount < 1) syncServiceOnOpen(retryCount + 1);
          return;
        }
        if (snap?.host && app.host) {
          if (snap.service) {
            app.service = snap.service;
            localServiceRev += 1;
            ctx.onServiceMutated?.();
          }
          app.host = keepSettingsAccess(snap.host, app.host, app.service);
          localHostRev += 1;
          ctx.onHostMutated?.();
          if (snap.hardwareEncoder) app.hardwareEncoder = snap.hardwareEncoder;
          hostSyncNeeded = false;
        }
        ctx.onChange();
        render();
      }
    } catch (_) { /* Keep current view if background service refresh fails. */ }
  }
  function remembered() { try { return localStorage.getItem(LAST_KEY); } catch (e) { return null; } }
  // The windows opened from the settings can show a key or a code, so they go first.
  let closing = false;
  function close(reason) {
    if (!dlg || closing) return;
    closing = true;
    try {
      TD.closeAbove(dlg, reason || 'close');
      dlg.close(reason || 'close');
    } finally { closing = false; }
  }

  // 'unsupported' 는 설정 보호가 없는 옛 서비스라고 백엔드가 답한 것. 답이 없거나 모르는 상태는 열린 것이 아님
  function isGateOpen(access) {
    const st = access?.gate?.state;
    return st === 'allowed' || st === 'unsupported';
  }

  function isUnrestrictedAccess(access) {
    const p = access?.policy;
    return p?.remote === 'allowAll' && p.local === 'off';
  }

  function open(tab) {
    const want = tab || remembered();
    const targetTab = TABS.some((x) => x.id === want) ? want : 'host';
    if (dlg) {
      cur = targetTab;
      render();
      const s = tabBar && tabBar.querySelector('[aria-selected="true"]');
      if (s) s.focus();
      syncServiceOnOpen();
      return;
    }
    // 잠금을 확인하는 중이거나 잠금 해제 창이 이미 떠 있으면 하나 더 열지 않음
    if (gateChecking) return;
    const gateDlg = document.querySelector('.sp-gate-dlg');
    if (gateDlg) {
      if (!gateDlg.contains(document.activeElement)) gateDlg.querySelector('.dlg-b input, .dlg-f button')?.focus();
      return;
    }
    // 값이 없으면(아직 못 받았거나 백엔드가 바뀌어 비움) 열기 전에 다시 확인
    const cachedAccess = ctx.getApp()?.host?.settingsAccess;
    const free = isGateOpen(cachedAccess) && isUnrestrictedAccess(cachedAccess);
    const unread = hostUnread(ctx.getApp()); // then it is the access of the app, and the service may have a lock
    if (free && !unread) {
      openSheet(targetTab);
      return;
    }
    void openGated(targetTab, free);
  }

  // 잠금 창을 띄울 모듈이 없음: 설정은 닫아 둔 채 이유와 [다시 시도]를 보여 줌
  function openGateMissing(targetTab) {
    const err = h('div', { class: 'err-msg', attrs: { role: 'alert' } });
    const retry = h('button', { class: 'btn dlg primary', type: 'button', text: t('다시 시도'), on: { click: async () => {
      retry.disabled = true;
      err.textContent = '';
      try { await TD.needModule('settingsAccess'); }
      catch (e) { err.textContent = ipc.errText(e); retry.disabled = false; retry.focus(); return; }
      if (!d.back.isConnected) return; // 그사이 사용자가 닫음
      d.close('done');
      open(targetTab);
    } } });
    const d = TD.dialog({
      size: 'sm', class: 'auth-modal sp-gate-dlg', title: t('설정을 지금 열 수 없음'),
      body: h('div', { class: 'dlg-b sp-gate-body' }, [
        h('p', { class: 'sp-gate-msg', text: t('설정 잠금을 확인하는 화면을 불러오지 못했습니다.') }),
        h('p', { class: 'sp-note', text: t('안전을 위해 확인될 때까지 설정을 열지 않습니다. 잠시 후 다시 시도해 주세요.') }),
        err,
      ]),
      foot: h('div', { class: 'dlg-f' }, [h('button', { class: 'btn dlg ghost', type: 'button', text: t('닫기'), on: { click: () => d.close('close') } }), retry]),
      initialFocus: retry,
    });
  }

  async function fetchAccess() {
    const access = await ipc.getSettingsAccess();
    const app = ctx.getApp();
    if (app && app.host && access) app.host.settingsAccess = access;
    return access;
  }

  let gateChecking = false;
  // `unlocked`: the app has no lock. If the service gives no answer, that lets the user in, to turn remote access off. The
  // service checks every change by itself.
  async function openGated(targetTab, unlocked = false) {
    let access = null;
    gateChecking = true;
    try {
      access = await fetchAccess();
      if (!access && unlocked) { openSheet(targetTab); return; }
      if (!isGateOpen(access) && !TD.settingsAccess) await TD.needModule('settingsAccess').catch(() => {});
    } catch (e) {
      if (unlocked) { openSheet(targetTab); return; }
      if (!TD.settingsAccess) await TD.needModule('settingsAccess').catch(() => {});
      presentGate(targetTab, null, ipc.errText(e));
      return;
    } finally { gateChecking = false; }
    presentGate(targetTab, access);
  }

  function presentGate(targetTab, access, problem = '', retried = false) {
    if (isGateOpen(access)) {
      openSheet(targetTab);
      return;
    }
    if (!TD.settingsAccess) { openGateMissing(targetTab); return; }
    const fromService = access ? whose(access) : answersNow(ctx.getApp());
    const pause = shownPause();
    const gate = {
      access,
      problem, retried,
      byService: fromService,
      fetchHostUnix: async () => {
        if (ipc && typeof ipc.getSettingsAccess === 'function') {
          const fresh = await ipc.getSettingsAccess().catch(() => null);
          if (fresh && fresh.hostUnix) {
            const latestApp = ctx.getApp();
            if (latestApp && latestApp.host) latestApp.host.settingsAccess = fresh;
            return fresh.hostUnix;
          }
        }
        return null;
      },
      t,
      onUnlock: async ({ pin, otp, isClosed }) => {
        let next;
        try { next = await unlock(pin, otp, fromService, pause); }
        catch (e) {
          if (!e.moved) throw e;
          TD.toast(ipc.errText(e), 'err', { key: 'set:gate' });
          if (!isClosed()) void openGated(targetTab); // what is needed now, if anything
          return;
        }
        if (isClosed()) { await lockAgain(); return; }
        const app = ctx.getApp();
        if (app && app.host && next) app.host.settingsAccess = next;
        ctx.onChange();
        if (isGateOpen(next)) {
          openSheet(targetTab);
        } else {
          void openGated(targetTab);
        }
      },
      onPause: async () => {
        await ipc.setHostPrivacyPaused(true);
        ctx.onChange();
      },
      onPaused: () => openGated(targetTab),
      // 일시정지한 연결도 복구를 막음
      remoteConnected: () => {
        const hs = ctx.getApp()?.hostSession;
        return !!hs && hs.state !== 'disconnected';
      },
      onRetry: fetchAccess,
      onAccess: (next, unread) => presentGate(targetTab, next, unread, !!unread),
      onRecover: async (clearCredentials, isClosed) => {
        let res = null, pinWorks = false;
        try { res = await ipc.recoverSettingsProtection(clearCredentials, t('설정 보호를 초기화하려면 본인 확인이 필요합니다.'), fromService); }
        catch (e) {
          // The recovery is done. Only the PIN was kept, because the service can read it again.
          if (TD.i18n.code(ipc.rawErr(e)) !== 'settings.recoveryPinWorks') throw e;
          pinWorks = true;
        }
        const app = ctx.getApp();
        if (app && app.host && res && res.access) app.host.settingsAccess = res.access;
        // 창을 연 뒤 서비스가 켜지거나 꺼졌을 수 있으므로 실제로 복구한 쪽의 응답을 우선. 앱이 복구했으면 localAuthSupported 가 생략됨
        if (!pinWorks) TD.toast(t(TD.settingsAccess.recoveryText(res?.access || { localAuthSupported: fromService }).done), 'ok', { key: 'set:recover' });
        ctx.onHostMutated?.();
        ctx.onChange();
        if (pinWorks) {
          if (isClosed()) await fetchAccess().catch(() => null); else await openGated(targetTab);
          TD.settingsAccess.openPinKeptDialog({ access: { localAuthSupported: fromService }, t, onConfirm: gate.onRecover, remoteConnected: gate.remoteConnected });
          return;
        }
        if (isClosed()) return;
        if (isGateOpen(res?.access)) openSheet(targetTab); else void openGated(targetTab);
      },
    };
    TD.settingsAccess.openGateDialog(gate);
  }

  function openSheet(targetTab) {
    cur = targetTab;
    if (dlg) { render(); const s = tabBar.querySelector('[aria-selected="true"]'); if (s) s.focus(); syncServiceOnOpen(); return; }
    // origin: 'pointer'(마우스 · 터치 클릭) → 포커스를 강제로 옮기지 않음(클릭 후 포커스링 버그) · 'keyboard' → 선택 탭에 포커스
    const pick = (id, origin) => {
      cur = id;
      try { localStorage.setItem(LAST_KEY, id); } catch (e) { /* 무시 */ }
      render();
      if (origin === 'pointer') return;
      const s = tabBar.querySelector('[aria-selected="true"]'); if (s) s.focus();
    };
    verEl = h('span', { class: 'ver-badge', text: 'v' + versionOf(ctx.getApp()), attrs: { 'aria-hidden': 'true' } });
    tabBar = h('div', { class: 'set-nav', attrs: { role: 'tablist', 'aria-label': t('설정 분류'), 'aria-orientation': 'vertical' } }, TABS.map((x) => h('button', {
      id: 'tab-' + x.id, type: 'button', data: { tab: x.id }, attrs: { role: 'tab', 'aria-controls': 'settings-panel', 'data-tip-pos': 'right' },
      on: { click: (e) => pick(x.id, e.detail > 0 || e.pointerType ? 'pointer' : 'keyboard') },
    }, [TD.icon(x.icon), h('span', { class: 'ell', text: t(x.label) }), h('span', { class: 'dot orange nav-warn', attrs: { 'aria-label': t('주의') }, hidden: true })])).concat([h('span', { class: 'set-nav-foot' }, [verEl])]));
    tabBar.addEventListener('keydown', (e) => {
      const i = TABS.findIndex((x) => x.id === cur), n = TABS.length;
      const j = { Home: 0, End: n - 1, ArrowUp: (i + n - 1) % n, ArrowDown: (i + 1) % n }[e.key];
      if (j === undefined) return;
      e.preventDefault();
      pick(TABS[j].id, 'keyboard');
    });
    panel = h('div', { class: 'set-pane', id: 'settings-panel', attrs: { role: 'tabpanel', tabindex: '-1' } });
    dlg = TD.dialog({
      class: 'settings', size: 'lg', title: t('설정'), closeLabel: t('설정 닫기'),
      body: h('div', { class: 'settings-body' }, [tabBar, panel]),
      initialFocus: tabBar.querySelector('#tab-' + cur),
      onClose: () => {
        const closedApp = ctx.getApp();
        const lastAccess = closedApp?.host?.settingsAccess;
        // 상태를 못 읽은 스냅샷에는 잠금 해제 여부가 없으므로, 그때는 잠그는 쪽을 택함
        // 원격으로 조작하는 중에 푼 잠금은 그 연결에 묶여 함께 끝남. 일시 중지 중이거나 끊긴 뒤라면 이 PC 앞에서 푼 것이므로 다시 잠금
        const hs = closedApp?.hostSession;
        const remoteControlled = hs?.state === 'connected' && !hs.privacyPaused;
        const hadLocalLease = Boolean(
          (lastAccess?.leaseActive || lastAccess?.gate?.state === 'unavailable') && !remoteControlled
        );
        clearTimeout(heldTimer);
        clearInterval(disarmTickTimer); disarmTickTimer = 0;
        if (secCtrl) { secCtrl.destroy(); secCtrl = null; }
        if (hostAuthCtrl) { hostAuthCtrl.destroy(); hostAuthCtrl = null; }
        hostAuthMount = null;
        endAuthRead(); endSecRead();
        authState.totpLoaded = authState.codesLoaded = false;
        authState.codes = [];
        authState.codesError = '';
        authState.error = '';
        secState.loaded = false;
        secState.entries = [];
        secState.diagSummary = null;
        secState.logRead = secState.diagRead = false;
        secState.logError = secState.diagError = '';
        tagDraft = null;
        peerFilter = 'all'; peerQuery = ''; composing = false; dlg = null; watchVdd(); panel = null; tabBar = null; verEl = null;
        for (const k of Object.keys(errs)) delete errs[k];
        const lock = hadLocalLease || proved;
        proved = false;
        if (lock && ipc && typeof ipc.lockSettings === 'function') {
          ipc.lockSettings().catch(() => {});
        }
      },
    });
    render();
    const s = tabBar.querySelector('[aria-selected="true"]'); if (s) s.focus();
    syncServiceOnOpen();
  }
  function init(c) { ctx = Object.assign(ctx, c); }
  TD.i18n.onChange(() => render());

  TD.settings = {
    init, open, close, render, savePrefs, warnings, keepSettingsAccess, adoptHostAnswer, readIfOutOfStep, APP_VERSION,
    isOpen: () => !!dlg,
    withProof: (change) => withProof(change, undefined, { outside: true }),
    takePrefs, timerOver, hostDoubt, notReceiving, unreadRule, readFirst, readScreens: lookVdd,
    turningHostOff: () => pendingSwitches.get('host') === false,
    renderDevices: () => { if (cur === 'devices') render(); },
    markHostSyncNeeded: () => { hostSyncNeeded = true; },
    hostSyncNeeded: () => hostSyncNeeded,
    clearHostSyncNeeded: () => { hostSyncNeeded = false; },
  };
})();

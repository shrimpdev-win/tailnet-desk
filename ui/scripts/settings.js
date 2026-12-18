/* 설정 v0.4.0 — LivingScape 2패인 글래스 시트 (760 × min(540, 창)).
 * v0.4: 탭 마우스 클릭은 포커스를 강제하지 않음(pick(id, origin)) · 언어 카드(균일 그리드 + 오른쪽 i-check) ·
 *       호스트 보안 › 파일 전송(받은 파일 저장 위치) · 시스템 › 가상 모니터(실제/가상 수 · 드라이버 상태 · 설치 · 추가/제거 · 정책 3종).
 * 왼쪽 176px 세로 내비(↑↓ · Home · End) / 오른쪽 h3 + 묶음 카드. 행 라벨 400 · 최소 34px · 컨트롤 오른쪽 정렬.
 * 원형 ? 버튼 0개: 긴 설명은 라벨 툴팁(키보드 포커스 가능) + 짧은 보조 문구. 상태는 점 + 글자.
 * v0.3: 화면 · 언어 탭(5개 라디오) · 스위치는 IPC 동안 aria-busy + 비활성, 실패하면 그 행 아래 오류 + [다시 시도] (B1)
 *       승인 팝업 = 항상 켜짐(B2, host.authModes) · 클립보드 자동 동기화 / 원격 PC 클립보드 자동 공유 · 버전 배지. */
(function () {
  'use strict';
  const TD = window.TD;
  const { h, ipc } = { h: TD.h, ipc: TD.ipc };
  const t = TD.t;
  const TABS = [
    { id: 'host', label: '호스트 보안', icon: 'shield' },
    { id: 'system', label: '시스템 · VDD', icon: 'settings' },
    { id: 'display', label: '화면 · 언어', icon: 'globe' },
    { id: 'about', label: '정보', icon: 'info' },
  ];
  const APP_VERSION = '1.1.0';
  const SOURCE_URL = 'https://github.com/shrimpdev-win/tailnet-desk';
  const LAST_KEY = 'td.settingsTab';
  const LANGS = ['system', 'ko', 'en', 'zh', 'ja'];
  let ctx = { getApp: () => null, onChange: () => {} };
  let cur = null;
  let installTimedOut = false;
  const errs = {}; // 행 키 → { msg, retry } — 실패한 행 아래 인라인 오류
  const pendingSwitches = new Map();
  const busy = new Set(); // IPC 진행 중인 행 키

  const lbl = (text, tip, sub) => h('span', { class: 'lbl' }, [
    h('span', { class: 'lbl-t', text, attrs: tip ? { 'data-tip': tip, tabindex: '0' } : null }),
    sub ? h('small', { class: 'lbl-sub', text: sub }) : null,
  ]);
  /* kv(라벨, 툴팁, 컨트롤, 보조, 행키) — 행키가 있고 그 행이 실패했으면 바로 아래에 오류 줄 */
  const errRow = (key) => {
    const er = key && errs[key];
    if (!er) return null;
    return h('div', { class: 'kv-err', attrs: { role: 'alert' } }, [
      TD.icon('warn', true), h('span', { class: 'grow', text: er.msg }),
      er.retry ? h('button', { class: 'btn ghost sm', type: 'button', text: t('다시 시도'), on: { click: () => { delete errs[key]; er.retry(); } } }) : null,
    ]);
  };
  const kv = (label, tip, control, sub, key) => {
    const row = h('div', { class: 'kv', data: key ? { row: key } : null }, [lbl(label, tip, sub), h('span', { class: 'val' }, [control])]);
    const er = errRow(key);
    return er ? [row, er] : row;
  };
  /* 진행 중 표시 + 실패 시 그 행 아래 오류 — 버튼형 동작 공용 */
  async function act(key, fn, okMsg) {
    if (busy.has(key)) return undefined;
    busy.add(key); delete errs[key]; render();
    try {
      const r = await fn();
      busy.delete(key);
      if (okMsg) TD.toast(okMsg, 'ok', { key: 'set:' + key });
      render();
      return r;
    } catch (e) {
      busy.delete(key);
      if (key === 'vddInstall' && TD.i18n.code(ipc.rawErr(e)) === 'vdd.installTimeout') installTimedOut = true;
      else errs[key] = { msg: ipc.errText(e), retry: () => act(key, fn, okMsg) };
      render();
      return undefined;
    }
  }
  const actBtn = (key, label, fn, o) => {
    const x = o || {};
    const pending = busy.has(key);
    const b = h('button', { class: 'btn sm' + (x.cls ? ' ' + x.cls : ''), type: 'button', id: x.id, disabled: !!x.disabled || pending, attrs: { 'aria-label': x.aria || null, 'aria-busy': pending ? 'true' : null, 'data-tip': x.tip || null }, on: { click: fn } }, [x.icon ? TD.icon(x.icon, true) : null, label]);
    return b;
  };
  const text = (s, mono, tip) => h('span', { class: 'val-text ell' + (mono ? ' mono' : ''), text: s, attrs: tip || s.length > 28 ? { 'data-tip': tip || s } : null });
  const group = (title, rows) => h('section', { class: 'set-group', attrs: { 'aria-label': title } }, [h('h4', { class: 'set-gh', text: title }), h('div', { class: 'set-card' }, [].concat(...rows.filter(Boolean)))]);

  async function guard(fn, okMsg) {
    try { const r = await fn(); if (okMsg) TD.toast(okMsg, 'ok'); return r; }
    catch (e) { TD.toast(ipc.errText(e), 'err'); return undefined; }
  }
  /* B1: 스위치 행 IPC — 진행 중 aria-busy · 비활성(낙관적 표시), 실패 시 원래 값으로 되돌리고 그 행 아래 오류 + [다시 시도] */
  function switchRow(key, label, on, call, opts) {
    const o = opts || {};
    const run = async (want) => {
      if (busy.has(key)) return;
      busy.add(key);
      pendingSwitches.set(key, want);
      delete errs[key];
      render();
      try {
        const r = await call(want);
        pendingSwitches.delete(key);
        if (o.ok) TD.toast(o.ok(want), 'ok', { key: 'set:' + key });
        busy.delete(key);
        if (o.done) o.done(r); else render();
      } catch (e) {
        busy.delete(key);
        pendingSwitches.delete(key);
        if (o.toastError) {
          TD.toast(ipc.errText(e), 'err', { key: 'set:' + key });
          render();
          return;
        }
        errs[key] = { msg: ipc.errText(e), retry: () => run(want) };
        render();
        const f = document.querySelector(`.set-pane [data-row="${key}"] + .kv-err button`); if (f) f.focus();
      }
    };
    const pending = busy.has(key);
    const sw = TD.switchBtn(on, label, (want) => run(want), { id: 'sw-' + key, disabled: o.disabled || pending });
    if (pending) { sw.setAttribute('aria-busy', 'true'); sw.setAttribute('aria-checked', String(pendingSwitches.get(key))); }
    return sw;
  }

  /* 주의가 필요한 분류 → 내비 · 타이틀바 ⚙ 에 주황 점 */
  function warnings(app) {
    const w = {};
    if (!app) return w;
    const host = app.host || {}, v = app.virtualDisplay, s = app.service;
    if (host.enabled && !host.firewallRuleActive) w.host = t('방화벽 규칙이 꺼져 있습니다');
    if (!s) w.system = t('TailnetDeskSvc가 중지되어 있습니다');
    else if (v && v.headlessDetected && !v.detected) w.system = t('가상 모니터가 필요합니다');
    return w;
  }

  // Render time in the local time zone with the app's active language.
  TD.deviceTime = (until) => {
    const date = new Date(until * 1000);
    const minutes = Math.ceil((date.getTime() - Date.now()) / 60000);
    if (!Number.isFinite(minutes) || minutes <= 0) return t('만료됨');
    const time = new Intl.DateTimeFormat(TD.i18n.lang, { month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit' }).format(date);
    const left = minutes < 60 ? t('{m}분 남음', { m: minutes }) : t('{h}시간 {m}분 남음', { h: Math.floor(minutes / 60), m: minutes % 60 });
    return left + ' · ' + t('{time} 만료', { time });
  };
  TD.deviceScope = (viewOnly) => viewOnly ? t('보기 전용') : t('원격 제어');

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
        app.deviceAccess.host = await ipc.setRememberPolicy(enabled);
        ctx.onChange();
      });
    });
    policyControl.classList.add('remember-policy');
    if (busy.has(key)) {
      policyControl.setAttribute('aria-busy', 'true');
      for (const button of policyControl.querySelectorAll('button')) button.disabled = true;
    }
    const help = policy.enabled
      ? t('매번 확인으로 바꾸거나 원격 허용을 끄거나 PIN을 변경·해제하면 모든 재접속 권한이 사라집니다.')
      : t('허용하면 승인이나 무인 PIN 인증 후 재인증을 건너뛸 수 있습니다. 원격 허용 설정은 바뀌지 않습니다.');
    const rows = [kv(label, null, policyControl, policy.enabled && app.host?.recovery?.reauthorizeDevices
      ? t('이전에 허용한 기기는 다음 연결 때 다시 인증해야 합니다.') : help, key)];
    for (const item of policy.devices || []) {
      if (item.expiresAtUnix * 1000 <= Date.now()) continue;
      const id = 'revoke-' + item.id;
      const name = TD.safeDisplay(item.peerName || item.peerIp);
      const details = [item.peerIp, TD.deviceScope(item.viewOnly), TD.deviceTime(item.expiresAtUnix)].join(' · ');
      rows.push(kv(name, name, actBtn(id, t('철회'), () => act(id, async () => {
        app.deviceAccess.host = await ipc.revokeRememberedDevice(item.id);
        ctx.onChange();
      }, t('재접속 권한을 철회했습니다.')), { cls: 'danger', aria: t('{name} 재접속 권한 철회', { name }) }), details, id));
    }
    return rows;
  }

  function localDevices(app) {
    const rows = (app.deviceAccess?.remembered || []).filter(item => item.expiresAtUnix * 1000 > Date.now()).map((item) => {
      const key = 'forget-' + item.id;
      const name = TD.safeDisplay(item.peerName || item.peerId);
      const detail = ctx.needsAuthentication?.(item) ? t(TD.i18n.CODES['auth.rememberExpired'])
        : TD.deviceScope(item.viewOnly) + ' · ' + TD.deviceTime(item.expiresAtUnix);
      return kv(name, name, actBtn(key, t('기억 삭제'), () => act(key, async () => {
        await ipc.forgetDevice(item.id);
        app.deviceAccess.remembered = app.deviceAccess.remembered.filter(other => other.id !== item.id);
        ctx.onChange();
      }, t('이 PC에서 접속 기억을 삭제했습니다.')), { aria: t('{name} 접속 기억 삭제', { name }) }), detail, key);
    });
    return rows.length ? group(t('이 PC에서 기억한 연결'), rows) : null;
  }

  /* ---------- 호스트 보안 ---------- */
  function hostPanel(app) {
    const host = app.host;
    const setHost = (hc) => { app.host = hc; ctx.onChange(); render(); };
    const modes = Array.isArray(host.authModes) ? host.authModes : ['hostApprovalPopup'].concat(host.unattendedPinConfigured ? ['unattendedPin'] : []);
    const pinOn = modes.includes('unattendedPin') || !!host.unattendedPinConfigured;
    const serviceSystem = !!(app.service && app.service.runningAsSystem);
    const uacOn = serviceSystem && (host.allowUacControl ?? host.uacControlReady) === true;
    // v1.1: 원격에서 이 PC 모니터를 가리도록 허용 — 기본 꺼짐. 구버전 백엔드(필드 없음)는 설정값으로 대체
    const curtainOn = (host.allowHostCurtain ?? app.uiPreferences?.allowHostCurtain) === true;
    return [
      group(t('접속 보안'), [
        kv(t('원격 허용'), t('켜면 이 PC의 Tailscale IP(100.x)에서만 연결을 받습니다.\nLAN · 공인 IP에는 열리지 않습니다.'),
          switchRow('host', t('원격 허용'), host.enabled, (on) => ipc.setHostEnabled(on), { ok: (on) => (on ? t('원격 허용 켜짐') : t('원격 허용 꺼짐')), done: setHost }),
          !host.enabled && host.recovery?.enableHost ? t('이전 설정의 계정을 확인할 수 없습니다. 연결을 받으려면 다시 켜세요.')
            : !host.enabled && host.firewallRuleActive ? t('꺼짐 · 방화벽 규칙만 남아 있어 다른 PC가 연결할 수 없습니다 · 켜거나 규칙을 끄세요') : t('같은 테일넷의 PC만 이 PC에 연결할 수 있습니다'), 'host'),
        ...rememberRows(app),
        // B2: 승인 팝업은 끌 수 없는 기본 인증 — 항상 켜짐(점 + 글자), 무인 PIN 은 추가 방식
        kv(t('연결 승인 팝업'), t('새 승인 요청은 이 PC에서 30초 안에 허용해야 합니다.'),
          TD.badge(t('항상 켜짐'), 'ok'), app.deviceAccess?.host?.enabled ? t('승인 또는 무인 PIN 인증 뒤 기기별로 기억할 수 있습니다.') : pinOn ? t('승인 팝업 + 무인 PIN') : t('승인 팝업만')),
        kv(t('무인 PIN'), t('이 PC 앞에 사람이 없어도 PIN으로 바로 연결하도록 허용합니다.\n숫자 6~12자리 · 반복/연속 숫자 금지 · 5회 실패 시 잠금.'),
          h('span', { class: 'acts2' }, pinOn
            ? [TD.badge(t('설정됨'), 'ok'), h('button', { class: 'btn sm', type: 'button', text: t('변경'), attrs: { 'aria-label': t('무인 PIN 변경') }, on: { click: () => pinDialog(setHost) } }), h('button', { class: 'btn sm danger', type: 'button', text: t('해제'), attrs: { 'aria-label': t('무인 PIN 해제') }, on: { click: async () => { const r = await guard(() => ipc.setUnattendedPin(false, null), t('무인 PIN 해제')); if (r) setHost(r); } } })]
            : [TD.badge(t('꺼짐'), ''), h('button', { class: 'btn sm', type: 'button', text: t('설정'), attrs: { 'aria-label': t('무인 PIN 설정') }, on: { click: () => pinDialog(setHost) } })]),
          !pinOn && host.recovery?.resetPin ? t('이전 PIN은 비활성화되었습니다. 무인 접속을 사용하려면 새 PIN을 설정하세요.') : t('기본은 꺼짐 · 승인 팝업만 사용')),
        kv(t('UAC 보안 화면 원격 제어'),
          t('켜면 원격 제어 중 관리자 권한 확인(UAC) 화면을 그대로 보고 조작할 수 있습니다.\n끄면 UAC 화면이 열릴 때 화면을 가리고 입력을 멈춥니다. 보기 전용 · 클립보드 · 파일 전송은 항상 차단됩니다.'),
          switchRow('allowUacControl', t('UAC 보안 화면 원격 제어'), uacOn, (on) => ipc.setAllowUacControl(on), {
            ok: (on) => (on ? t('UAC 보안 화면 원격 제어 켜짐') : t('UAC 보안 화면 원격 제어 꺼짐')),
            done: setHost,
            disabled: !serviceSystem,
          }),
          !serviceSystem
            ? t('Windows 시스템 서비스(TailnetDeskSvc)가 설치·실행 중일 때만 사용할 수 있습니다')
            : uacOn
              ? t('기본 켜짐 · 관리자 권한 확인(UAC) 창을 원격으로 보고 조작합니다')
              : t('꺼짐 · UAC 화면이 열리면 원격 화면과 입력을 일시 중지합니다'),
          'allowUacControl'),
        kv(t('호스트 화면 가리기 허용'),
          t('켜면 원격 제어 중인 상대가 이 PC의 모니터를 검은 화면으로 가릴 수 있습니다.\n이 PC 앞에서는 Ctrl+Alt+Shift+Esc로 언제든 바로 해제할 수 있고, 연결이 끝나면 자동으로 풀립니다. 보기 전용 연결에서는 사용할 수 없습니다.'),
          switchRow('allowHostCurtain', t('호스트 화면 가리기 허용'), curtainOn, (on) => ipc.setAllowHostCurtain(on), {
            ok: (on) => (on ? t('호스트 화면 가리기 허용 켜짐') : t('호스트 화면 가리기 허용 꺼짐')),
            // 설정 저장 큐가 옛 값으로 덮어쓰지 않도록 설정 스냅숏도 같이 맞춤
            done: (hc) => {
              const now = hc ? hc.allowHostCurtain === true : !curtainOn;
              if (app.uiPreferences) app.uiPreferences.allowHostCurtain = now;
              if (committedPrefs) committedPrefs.allowHostCurtain = now;
              if (hc) setHost(hc); else render();
            },
          }),
          curtainOn
            ? t('켜짐 · 원격 제어 중인 상대가 이 PC 모니터를 가릴 수 있습니다 · Ctrl+Alt+Shift+Esc로 해제')
            : t('기본 꺼짐 · 상대가 이 PC 모니터를 가릴 수 없습니다'),
          'allowHostCurtain'),
      ]),
      group(t('연결 받기'), [
        kv(t('수신 주소'), t('Tailscale 인터페이스(100.64.0.0/10)에만 바인딩합니다.'), !host.enabled
          ? TD.badge(t('꺼짐'), '') : host.bindIp ? text(host.bindIp + ':' + host.port, true) : text(t('수신 주소 확인 중'))),
        kv(t('방화벽 규칙'), t('Windows 방화벽에 "Tailscale 100.64.0.0/10 → TCP {port}" 규칙만 추가합니다.', { port: host.port }),
          // 원격 허용이 꺼진 채 규칙만 남은 경우에도 규칙을 끌 수 있게 (켜기는 원격 허용이 켜졌을 때만)
          switchRow('firewall', t('방화벽 규칙'), host.firewallRuleActive, (on) => ipc.setHostFirewall(on), { ok: (on) => (on ? t('방화벽 규칙 추가') : t('방화벽 규칙 제거')), done: setHost, disabled: !host.enabled && !host.firewallRuleActive }),
          host.enabled && !host.firewallRuleActive ? t('꺼져 있으면 다른 PC가 연결하지 못할 수 있습니다') : null, 'firewall'),
        kv(t('호스트 지문'), t('연결하는 쪽에 표시되는 이 PC의 TLS 인증서 SHA-256 지문입니다.'), host.hostFingerprintSha256
          ? h('span', { class: 'acts2' }, [text(host.hostFingerprintSha256.slice(0, 14) + '…', true, host.hostFingerprintSha256), TD.ib('copy', t('호스트 지문 복사'), () => copy(host.hostFingerprintSha256, t('지문 복사')), { tip: t('지문 복사') })])
          : TD.badge(t('없음'), '')),
      ]),
      localDevices(app),
      group(t('파일 전송'), [recvDirRow(app)]),
    ].filter(Boolean);
  }
  function pinDialog(setHost) {
    const noteId = 'pin-note';
    const mk = (label, af) => h('input', { class: 'field pin', type: 'password', attrs: { inputmode: 'numeric', autocomplete: 'new-password', maxlength: '12', 'aria-label': label, 'aria-describedby': noteId, 'data-autofocus': af ? '' : null } });
    const a = mk(t('새 PIN'), true), b = mk(t('PIN 확인'), false);
    const err = h('div', { class: 'err-msg', attrs: { 'aria-live': 'polite' } });
    const clearPin = () => { a.value = ''; b.value = ''; };
    let saving = false;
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
      try { const r = await ipc.setUnattendedPin(true, pin); d.close('saved'); TD.toast(t('무인 PIN 저장'), 'ok'); setHost(r); }
      catch (e) { err.textContent = ipc.errText(e).replace(/^invalid pin policy:\s*/, ''); }
      finally {
        saving = false;
        if (saveBtn.isConnected) { saveBtn.disabled = false; saveBtn.removeAttribute('aria-busy'); }
      }
    };
    [a, b].forEach((i) => i.addEventListener('keydown', (e) => { if (e.isComposing || e.keyCode === 229) return; if (e.key === 'Enter') save(); }));
    const d = TD.dialog({
      title: t('무인 PIN'), size: 'sm', onClose: clearPin,
      body: h('div', { class: 'dlg-b' }, [
        kv(t('새 PIN'), null, a), kv(t('PIN 확인'), null, b),
        h('p', { class: 'note', id: noteId, text: t('숫자 6~12자리 · 반복(111111) · 연속(123456) 숫자 불가. PBKDF2 해시로만 저장됩니다.') }),
        err,
      ]),
      foot: h('div', { class: 'dlg-f' }, [
        h('button', { class: 'btn dlg ghost', type: 'button', text: t('취소'), on: { click: () => d.close('cancel') } }),
        saveBtn,
      ]),
    });
  }

  /* ---------- 시스템 · VDD ---------- */
  function systemPanel(app) {
    const s = app.service, v = app.virtualDisplay, enc = app.hardwareEncoder;
    const serviceSystem = !!(s && s.runningAsSystem);
    const uacOn = serviceSystem && (app.host?.allowUacControl ?? app.host?.uacControlReady) === true;
    const desk = { default: [t('사용자 데스크톱'), 'ok'], winlogon: [t('잠금 · 로그인'), 'warn'], screenSaver: [t('화면 보호기'), 'warn'] }[s && s.activeDesktop] || [t('알 수 없음'), ''];
    return [
      group(t('서비스'), [
        kv('TailnetDeskSvc', null, s ? TD.badge(s.runningAsSystem ? t('실행 중') : t('사용자 권한'), s.runningAsSystem ? 'ok' : 'warn', 'v' + s.version + ' · ' + s.pipeName) : TD.badge(t('중지됨'), 'err')),
        kv(
          t('UAC 보안 화면 제어'),
          null,
          !serviceSystem ? TD.badge(t('서비스 필요'), 'warn') : uacOn ? TD.badge(t('활성'), 'ok') : TD.badge(t('꺼짐'), ''),
          !serviceSystem ? t('Windows 시스템 서비스(TailnetDeskSvc)가 필요합니다') : uacOn ? null : t('설정 › 호스트 보안에서 켤 수 있습니다'),
          'uacControl'
        ),
        kv(t('활성 데스크톱'), t('현재 콘솔 세션의 입력 데스크톱입니다.'), TD.badge(desk[0], desk[1])),
        kv('Ctrl+Alt+Del', t('원격에서 SAS(Ctrl+Alt+Del)를 보내려면 설치 시 "SoftwareSASGeneration" 정책 옵션을 켜야 합니다.'), TD.badge(s && s.sasPolicyEnabled ? t('허용') : t('꺼짐'), s && s.sasPolicyEnabled ? 'ok' : '')),
      ]),
      group(t('화면 캡처'), [
        kv(t('하드웨어 인코더'), t('Media Foundation H.264 하드웨어 인코더. 없으면 Dirty-Rect + zlib로 대체합니다.'), enc && enc.mfH264Available ? TD.badge(enc.preferredVendor || 'H.264', 'ok', 'Media Foundation H.264') : TD.badge(t('소프트웨어'), 'warn', (enc && enc.fallbackReason) || 'Dirty-Rect + zlib')),
        kv(t('상태 다시 확인'), null, h('button', { class: 'btn sm', type: 'button', attrs: { 'aria-label': t('시스템 상태 다시 확인') }, on: { click: refreshSystem } }, [TD.icon('retry', true), t('다시 확인')])),
      ]),
    ].concat(vddGroups(app));
  }

  /* ---------- §11.3 가상 모니터(VDD) — 실제 N / 가상 M / 드라이버 상태 분리 표시 ---------- */
  const VDD_STATES = { notInstalled: ['미설치', ''], ready: ['준비됨', 'ok'], restartRequired: ['재시작 필요', 'warn'], enumerationError: ['열거 오류', 'err'] };
  function vddState(v) {
    if (!v) return 'notInstalled';
    if (VDD_STATES[v.driverState]) return v.driverState;
    return v.detected ? 'ready' : 'notInstalled'; // 구버전 백엔드(필드 없음)
  }
  async function reloadVdd(app) {
    const v = await ipc.getVirtualDisplayStatus().catch(() => null);
    if (v) app.virtualDisplay = v;
    ctx.onChange(); render();
  }
  async function changeVdd(app, operation, failure) {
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
    const physical = Number.isFinite(v.physicalCount) ? v.physicalCount : null;
    const virtual = Number.isFinite(v.virtualCount) ? v.virtualCount : managed.length;
    const p = Object.assign({}, DEFAULT_PREFS, app.uiPreferences || {});
    const guide = v.installGuidanceUrl || v.installGuideUrl;
    const rows = [
      kv(t('모니터 구성'), t('이 PC에 연결된 실제 모니터와 가상 모니터(VDD) 수입니다.\n모니터가 없는(헤드리스) PC는 가상 모니터가 있어야 원격 화면이 생깁니다.'),
        h('span', { class: 'acts2 vdd-count' }, [
          TD.badge(physical == null ? t('실제 —') : t('실제 {n}', { n: physical }), physical === 0 ? 'warn' : ''),
          TD.badge(t('가상 {n}', { n: virtual }), virtual ? 'ok' : ''),
        ]), v.headlessDetected ? t('실제 모니터가 없습니다 · 가상 모니터가 필요합니다') : null),
      kv(t('가상 모니터 드라이버'), t('MIT 라이선스 MttVDD(Virtual Display Driver)를 씁니다.\n설치 파일은 고정 HTTPS 주소 · 크기 · SHA-256 · 코드 서명을 확인한 뒤 실행합니다.'),
        TD.badge(t(stLabel), stTone, v.driverName || 'MttVDD'),
        st === 'restartRequired' ? t('PC를 다시 시작하면 가상 모니터를 쓸 수 있습니다') : st === 'enumerationError' ? t('드라이버 상태를 읽지 못했습니다 · 다시 확인하거나 다시 설치하세요') : null, 'vddState'),
    ];
    if (st === 'notInstalled' || st === 'enumerationError') {
      if (installTimedOut) {
        rows.push(kv(t('MttVDD 설치'), null, actBtn('vddRefresh', t('상태 새로고침'), () => act('vddRefresh', async () => {
          const status = await ipc.getVirtualDisplayStatus();
          if (!status) throw new Error('[td:vdd.enumerationError]');
          ctx.getApp().virtualDisplay = status;
          installTimedOut = false;
          ctx.onChange();
        }), { id: 'vdd-refresh', icon: 'sync' }), t(TD.i18n.CODES['vdd.installTimeout']), 'vddRefresh'));
      } else rows.push(kv(t('MttVDD 설치'), t('관리자 권한 확인(UAC) 창이 열립니다. 설치 후 다시 시작이 필요할 수 있습니다.'),
        h('span', { class: 'acts2' }, [
          actBtn('vddInstall', busy.has('vddInstall') ? t('설치 중…') : t('MttVDD 설치 시작'), () => act('vddInstall', async () => { const r = await ipc.installVirtualDisplay(); if (r) app.virtualDisplay = r; ctx.onChange(); return r; }, t('가상 모니터 드라이버 설치 완료')), { id: 'vdd-install', icon: 'download', cls: 'primary' }),
          guide ? TD.ib('copy', t('VDD 설치 안내 링크 복사'), () => copy(guide, t('설치 안내 링크 복사')), { tip: t('설치 안내 링크 복사') }) : null,
        ]), null, 'vddInstall'));
    }
    if (st === 'ready') {
      rows.push(kv(t('관리 중인 가상 모니터 {n}개', { n: managed.length }), t('이 PC에 1920 × 1080 · 60Hz 가상 모니터를 하나 만듭니다.'),
        actBtn('vddAdd', t('가상 모니터 추가'), () => act('vddAdd', () => changeVdd(app, () => ipc.addVirtualMonitor(null, 1920, 1080, 60), '[td:vdd.addFailed]'), t('가상 모니터를 추가했습니다')), { id: 'vdd-add', icon: 'plus', disabled: v.canManage === false }),
        null, 'vddAdd'));
      managed.forEach((id) => {
        const key = 'vddRm' + id;
        rows.push(kv(t('가상 모니터 #{id}', { id }), t('TailnetDesk가 만든 가상 모니터입니다.'),
          actBtn(key, t('제거'), () => act(key, () => changeVdd(app, () => ipc.removeVirtualMonitor(null, id), '[td:vdd.removeFailed]'), t('가상 모니터를 제거했습니다')), { cls: 'danger', icon: 'trash', aria: t('가상 모니터 #{id} 제거', { id }) }),
          null, key));
      });
    }
    const pol = (key, label, tip, field, sub) => kv(label, tip, prefSwitch(app, key, label, field), sub, key);
    return [
      group(t('가상 모니터'), rows),
      group(t('가상 모니터 정책'), [
        pol('vddAuto', t('화면이 없을 때 1개 자동 만들기'), t('드라이버가 준비된 상태에서 실제 모니터가 없으면, 인증이 끝난 연결에 1920 × 1080 · 60Hz 가상 모니터를 하나 켭니다.'), 'autoCreateVddOnHeadless'),
        pol('vddRemote', t('원격에서 가상 화면 추가/제거 허용'), t('연결한 PC가 뷰어에서 이 PC의 가상 모니터를 추가 · 제거할 수 있습니다.\nTailnetDesk가 만든 가상 모니터만 제거할 수 있습니다.'), 'allowRemoteVddControl', t('기본 꺼짐')),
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
      if (r) app.uiPreferences = r;
      TD.toast(t('받은 파일 저장 위치를 바꿨습니다'), 'ok', { key: 'recv-dir' });
      return r;
    }).then(() => { const b = document.getElementById('recv-pick'); if (b) b.focus(); });
    const reset = () => act('recvDir', async () => {
      const r = await ipc.setFileReceiveDir(null);
      if (r) app.uiPreferences = r;
      TD.toast(t('받은 파일 저장 위치를 기본값으로 되돌렸습니다'), 'ok', { key: 'recv-dir' });
      return r;
    }).then(() => { const b = document.getElementById('recv-pick'); if (b) b.focus(); });
    const openDir = () => ipc.openDownloadsFolder().catch((e) => { errs.recvDir = { msg: ipc.errText(e) }; render(); });
    const pathEl = dir
      ? h('span', { class: 'recv-path mono ell', text: dir, attrs: { 'data-tip': dir, tabindex: '0', 'aria-label': t('받은 파일 저장 위치 {path}', { path: dir }) } })
      : h('span', { class: 'recv-path' }, [TD.badge(t('기본값'), ''), h('span', { class: 'mono ell', text: t('다운로드\\TailnetDesk'), attrs: { 'data-tip': t('다운로드\\TailnetDesk') } })]);
    const row = h('div', { class: 'kv stack recv-dir', data: { row: 'recvDir' }, attrs: { 'aria-busy': pending ? 'true' : null } }, [
      lbl(t('받은 파일 저장 위치'), t('뷰어에서 가져온 파일은 선택한 로컬 폴더에 저장됩니다. Windows 서비스가 직접 받은 파일은 다운로드 폴더의 TailnetDesk에 저장됩니다.'), t('진행 중인 전송은 원래 폴더에 저장됩니다')),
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
    const [sRes, vRes, snapRes] = await Promise.allSettled([
      ipc.getServiceStatus(),
      ipc.getVirtualDisplayStatus(),
      ipc.getAppState(),
    ]);
    let failed = null;
    if (sRes.status === 'fulfilled') app.service = sRes.value;
    else failed = sRes.reason;
    if (vRes.status === 'fulfilled') app.virtualDisplay = vRes.value;
    else if (!failed) failed = vRes.reason;
    if (snapRes.status === 'fulfilled' && snapRes.value?.host && app.host) {
      app.host.uacControlReady = snapRes.value.host.uacControlReady;
      app.host.allowUacControl = snapRes.value.host.allowUacControl;
      if (snapRes.value.host.allowHostCurtain != null) app.host.allowHostCurtain = snapRes.value.host.allowHostCurtain;
    }
    ctx.onChange();
    render();
    if (failed) TD.toast(ipc.errText(failed), 'err', { key: 'sys-refresh' });
    else TD.toast(t('상태 갱신'), 'ok', { key: 'sys-refresh' });
  }

  /* ---------- 화면 · 언어 ---------- */
  const DEFAULT_PREFS = {
    theme: 'system', closeToTray: true, defaultQuality: 'auto', showRemoteBanner: false, language: 'system', hiddenToolbarItems: TD.DEFAULT_HIDDEN, toolbarDefaultsV2: true, clipboardAutoSync: true, shareClipboardToViewer: true, peerConnectPresets: {},
    toolbarClickOnly: false, fileReceiveDir: null, peerAliases: {}, magneticSnap: true, autoCreateVddOnHeadless: false, allowRemoteVddControl: false, cleanupTempVddOnDisconnect: false, autoStartWithWindows: false, allowUacControl: true, allowHostCurtain: false,
  };
  /* 설정 저장(낙관적 표시 · 단일 직렬 큐) — 실패한 필드만 되돌리고 그 행 아래 오류 + [다시 시도] */
  let prefsTail = Promise.resolve();
  let prefsApp = null, committedPrefs = null;
  const queuedPrefs = [];
  function mergedPrefs() {
    return Object.assign({}, committedPrefs || DEFAULT_PREFS, ...queuedPrefs.map((item) => item.patch));
  }
  function savePrefs(app, patch, key) {
    if (!queuedPrefs.length || prefsApp !== app) {
      prefsApp = app;
      committedPrefs = Object.assign({}, DEFAULT_PREFS, app.uiPreferences || {});
    }
    const op = { patch: Object.assign({}, patch), key };
    queuedPrefs.push(op);
    busy.add(key);
    delete errs[key];
    const optimistic = mergedPrefs();
    app.uiPreferences = optimistic;
    if (Object.hasOwn(op.patch, 'theme') && op.patch.theme) ipc.applyTheme(op.patch.theme);
    if (Object.hasOwn(op.patch, 'language') && op.patch.language) TD.i18n.setPref(op.patch.language, { user: true });
    render();
    const task = prefsTail.then(async () => {
      const payload = Object.assign({}, DEFAULT_PREFS, committedPrefs || {}, op.patch);
      try {
        const r = await ipc.updateUiPreferences(payload);
        const idx = queuedPrefs.indexOf(op);
        if (idx >= 0) queuedPrefs.splice(idx, 1);
        committedPrefs = Object.assign({}, DEFAULT_PREFS, r || payload);
        delete errs[key];
        const next = queuedPrefs.length ? mergedPrefs() : (r || committedPrefs);
        app.uiPreferences = next;
        ipc.applyTheme(next.theme);
        if (next.language && TD.i18n.pref !== next.language) TD.i18n.setPref(next.language);
      } catch (e) {
        const idx = queuedPrefs.indexOf(op);
        if (idx >= 0) queuedPrefs.splice(idx, 1);
        const next = mergedPrefs();
        app.uiPreferences = next;
        if (Object.hasOwn(op.patch, 'theme')) ipc.applyTheme(next.theme);
        if (Object.hasOwn(op.patch, 'language')) TD.i18n.setPref(next.language || 'system');
        errs[key] = { msg: ipc.errText(e), retry: () => savePrefs(app, patch, key) };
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
  function prefSwitch(app, key, label, field) {
    const p = Object.assign({}, DEFAULT_PREFS, app.uiPreferences || {});
    const sw = TD.switchBtn(!!p[field], label, (on) => savePrefs(app, { [field]: on }, key), { id: 'sw-' + key, disabled: busy.has(key) });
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
    const sw = (key, label, field) => prefSwitch(app, key, label, field);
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
      group(t('언어'), [langRow, langErr]),
      group(t('표시'), [
        kv(t('테마'), t('"시스템"은 Windows 밝게/어둡게 설정을 따라갑니다.'), segControl(t('테마'), [{ label: t('시스템'), value: 'system' }, { label: t('밝게'), value: 'light' }, { label: t('어둡게'), value: 'dark' }], p.theme, 'theme', (v) => save({ theme: v }, 'theme')), null, 'theme'),
        kv(t('기본 화질'), t('새 연결의 시작 화질입니다. 뷰어 툴바에서 언제든 바꿀 수 있습니다.'), segControl(t('기본 화질'), [{ label: t('자동'), value: 'auto' }, { label: t('선명'), value: 'sharpText' }, { label: t('균형'), value: 'balanced' }, { label: t('저대역'), value: 'lowBandwidth' }], p.defaultQuality, 'quality', (v) => save({ defaultQuality: v }, 'quality')), null, 'quality'),
      ]),
      group(t('클립보드'), [
        kv(t('클립보드 자동 동기화'), t('원격 PC에 연결하면 텍스트 · 이미지 클립보드를 양방향으로 자동 동기화합니다.\n뷰어 툴바의 클립보드 버튼에서 연결마다 끌 수 있습니다.'), sw('clipAuto', t('클립보드 자동 동기화'), 'clipboardAutoSync'), t('내가 원격 제어할 때 · 텍스트 · 이미지'), 'clipAuto'),
        kv(t('원격 PC 클립보드 자동 공유'), t('이 PC가 원격 제어되는 동안 이 PC에서 복사한 내용을 연결한 PC로 자동으로 보냅니다.\n끄면 상대가 [가져오기]를 눌러도 보내지 않습니다.'), sw('clipShare', t('원격 PC 클립보드 자동 공유'), 'shareClipboardToViewer'), t('이 PC가 원격 제어될 때 이 PC 클립보드를 보냄'), 'clipShare'),
      ]),
      group(t('트레이'), [
        kv(t('닫으면 트레이로'), t('창을 닫아도 원격 허용이 유지되도록 알림 영역에서 계속 실행합니다.'), sw('tray', t('닫으면 트레이로'), 'closeToTray'), null, 'tray'),
        kv(t('Windows 시작 시 자동 실행'), null,
          switchRow('autoStart', t('Windows 시작 시 자동 실행'), p.autoStartWithWindows, ipc.setAutoStart, {
            toastError: true,
            done: (prefs) => { app.uiPreferences = prefs; render(); },
          }), t('로그인하면 트레이에서 조용히 시작합니다'), 'autoStart'),
        kv(t('원격 제어 중 표시'), t('이 PC가 원격 제어되는 동안 트레이 아이콘 툴팁과 메뉴에 "원격 제어 중 (피어명)"이 표시되고 메뉴에서 바로 끊을 수 있습니다.'), text(t('트레이 아이콘 · 메뉴'))),
      ]),
    ];
  }

  /* ---------- 정보 ---------- */
  const versionOf = (app) => (app && app.appVersion) || APP_VERSION;
  function aboutPanel(app) {
    const ver = versionOf(app);
    return [
      group(t('버전'), [
        kv(t('버전'), null, h('span', { class: 'acts2' }, [text('TailnetDesk', true), h('span', { class: 'ver-badge', text: 'v' + ver })])),
        kv(t('코드 서명'), t('Windows 설치 파일 코드 서명은 SignPath Foundation의 무료 오픈소스 코드 서명 프로그램 지원을 받을 예정입니다.'), TD.badge(t('SignPath 예정'), '')),
      ]),
      group(t('라이선스'), [
        kv(t('라이선스'), 'GNU General Public License v3.0', TD.badge('GPL-3.0', 'info')),
        kv(t('보증'), t('이 프로그램은 관련 법률이 허용하는 범위에서 어떠한 보증도 없이 "있는 그대로" 제공됩니다(GPL-3.0 제15·16조).'), text(t('무보증 (NO WARRANTY)'))),
        kv(t('소스 코드'), SOURCE_URL, h('span', { class: 'acts2' }, [text('github.com/shrimpdev-win/tailnet-desk', true, SOURCE_URL), TD.ib('copy', t('소스 코드 주소 복사'), () => copy(SOURCE_URL, t('소스 주소 복사')), { tip: t('주소 복사') })])),
        kv(t('오픈소스 고지'), t('포함된 서드파티 구성요소의 라이선스는 설치 폴더의 THIRD_PARTY_NOTICES.md에 있습니다.'), text('THIRD_PARTY_NOTICES.md', true)),
      ]),
    ];
  }

  async function copy(textValue, msg) {
    try { await navigator.clipboard.writeText(textValue); TD.toast(msg, 'ok'); } catch (e) { TD.toast(t('클립보드에 쓸 수 없습니다'), 'err'); }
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
  function render() {
    if (!dlg || !panel) return;
    const app = ctx.getApp();
    renderNav();
    if (dlg.titleEl) dlg.titleEl.textContent = t('설정');
    const x = dlg.el.querySelector('.dlg-x'); if (x) { x.setAttribute('aria-label', t('설정 닫기')); x.dataset.tip = t('닫기 · Esc'); }
    const tabId = 'tab-' + cur;
    const same = panel.getAttribute('aria-labelledby') === tabId;
    const focusable = () => Array.from(panel.querySelectorAll('button, input, [tabindex="0"]'));
    const act = document.activeElement;
    const actId = act && panel.contains(act) ? act.id : null;
    const fi = same ? focusable().indexOf(act) : -1;
    panel.setAttribute('aria-labelledby', tabId);
    const make = { host: hostPanel, system: systemPanel, display: displayPanel, about: aboutPanel };
    const body = app ? make[cur](app) : [group(t('불러오는 중'), [kv(t('상태'), null, TD.badge(t('불러오는 중'), 'busy'))])];
    const top = panel.scrollTop;
    panel.replaceChildren(...body);
    panel.scrollTop = same ? top : 0;
    const byId = actId ? panel.querySelector('#' + CSS.escape(actId)) : null;
    if (byId && !byId.disabled) byId.focus({ preventScroll: true });
    else if (fi >= 0) { const f = focusable()[fi]; if (f && !f.disabled) f.focus({ preventScroll: true }); else panel.focus({ preventScroll: true }); }
  }
  function remembered() { try { return localStorage.getItem(LAST_KEY); } catch (e) { return null; } }
  function open(tab) {
    const want = tab || remembered();
    cur = TABS.some((x) => x.id === want) ? want : 'host';
    if (dlg) { render(); const s = tabBar.querySelector('[aria-selected="true"]'); if (s) s.focus(); return; }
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
      onClose: () => { dlg = null; panel = null; tabBar = null; verEl = null; for (const k of Object.keys(errs)) delete errs[k]; },
    });
    render();
    const s = tabBar.querySelector('[aria-selected="true"]'); if (s) s.focus();
  }
  function init(c) { ctx = Object.assign(ctx, c); }
  TD.i18n.onChange(() => render());

  TD.settings = { init, open, render, warnings, APP_VERSION, isOpen: () => !!dlg };
})();

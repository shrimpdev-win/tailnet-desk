/* TailnetDesk v1.3.0 — 보안 기록 탭 모듈 (1안 · 리스트 최우선 정석형)
 * HTML 문자열 주입 0건 · 인라인 style 0건 · 이모지 0건 · 클립보드 에코 및 경로 노출 차단. */
(function () {
  'use strict';

  const root = typeof window !== 'undefined' ? window : globalThis;
  const TD = (root.TD = root.TD || {});

  const IPV4_RE = /^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})(:\d+)?$/;
  const DIAG_IPV4_RE = /\b(?:25[0-5]|2[0-4]\d|1?\d?\d)(?:\.(?:25[0-5]|2[0-4]\d|1?\d?\d)){3}\b/g;
  const DIAG_WIN_PATH_RE = /(?:[A-Za-z]:\\|\\\\[^\s\\]+\\)[^\s"']*/g;
  const DIAG_ENV_PATH_RE = /%(?:ProgramData|USERPROFILE|APPDATA|LOCALAPPDATA|TEMP|TMP)%/gi;
  const VALID_TABS = new Set(['access', 'alerts', 'diag']);
  const VALID_TONES = new Set(['ok', 'warn', 'err', 'vio', '']);

  // 백엔드 보안 로그 camelCase 이벤트명 -> 한국어 원문 i18n 키 (4개 언어 번역 대상)
  const EVENT_LABELS = Object.freeze({
    sessionAccepted: '원격 연결 허용됨',
    sessionEnded: '원격 연결 종료됨',
    authFailed: '인증 실패',
    rateLimited: '인증 시도 일시 제한',
    blockedPeer: '수신 차단 정책으로 연결 거절',
    approvalCancelled: '승인 전에 상대가 취소함',
    hostEnabled: '원격 허용 켜짐',
    hostDisabled: '원격 허용 꺼짐',
    hostDisarmed: '원격 허용 자동 해제됨',
    pinChanged: '무인 PIN 변경됨',
    totpConfigured: '2차 인증 OTP 등록됨',
    unattendedAuthChanged: '무인 인증 방식 변경됨',
    totpDisabled: '2차 인증 OTP 해제됨',
    oneTimeCodeIssued: '1회용 접속 코드 발급됨',
    oneTimeCodeRevoked: '1회용 접속 코드 폐기됨',
    rememberPolicyChanged: '24시간 인증 유지 설정 변경됨',
    deviceRevoked: '24시간 인증 유지 철회됨',
    peerPolicyChanged: '기기별 수신 정책 변경됨',
    defaultPolicyChanged: '기본 수신 정책 변경됨',
    peerTagPolicyChanged: 'Tailscale 태그 제한 변경됨',
    peerViewOnlyChanged: '기기별 보기 전용 제한 변경됨',
    hostOptionsChanged: '원격 수신 보안 옵션 변경됨',
    hevcChanged: 'HEVC 인코딩 설정 변경됨',
    curtainChanged: '모니터 가리기 설정 변경됨',
    autoLockChanged: '연결 종료 시 자동 잠금 변경됨',
    disarmTimerChanged: '자동 해제 타이머 변경됨',
    ghostPointerChanged: '원격 포인터 표시 설정 변경됨',
    preLoginChanged: '로그인 전 원격 접속 변경됨',
    settingsProtectionChanged: '설정 보호 변경됨',
    settingsUnlockOk: '설정 잠금 해제됨',
    settingsUnlockDenied: '설정 잠금 해제 실패',
    settingsBlockedRemote: '원격 세션의 설정 접근 차단됨',
    settingsProtectionRecovered: '관리자 권한으로 설정 보호 복구됨',
    settingsProtectionRecoveryFailed: '설정 보호 복구 일부 실패',
    cleared: '보안 기록 비워짐',
  });

  // 백엔드 보안 로그 고정 detail 키워드 -> 한국어 원문 i18n 키
  const DETAIL_LABELS = Object.freeze({
    viewOnly: '보기 전용',
    control: '원격 제어',
    enabled: '켜짐',
    disabled: '꺼짐',
    approval: '승인 팝업',
    pin: '무인 PIN',
    resume: '세션 복구',
    remote: '원격',
    local: '로컬',
    policyOnly: '정책만 초기화',
    clearCredentials: 'PIN·OTP 함께 삭제',
    rememberedDevice: '24시간 인증 유지',
    totp: 'OTP 인증',
    oneTimeCode: '1회용 접속 코드',
    pinOnly: 'PIN만',
    totpOnly: 'OTP 단독',
    pinAndTotp: 'PIN + OTP',
    normal: '기본 허용',
    alwaysApprove: '항상 승인',
    blocked: '수신 차단',
    allowAll: '모두 허용',
    restricted: '제한됨',
    allowlistOnly: '선택 기기만 허용',
    autoLockEnabled: '연결 종료 시 PC 자동 잠금 켜짐',
    autoLockDisabled: '연결 종료 시 PC 자동 잠금 꺼짐',
    ghostPointerEnabled: '원격 포인터 표시 허용 켜짐',
    ghostPointerDisabled: '원격 포인터 표시 허용 꺼짐',
    disarmScheduled: '자동 해제 예약됨',
    disarmCleared: '자동 해제 취소됨',
  });

  function singleLine(value) {
    return safeDisplay(value).replace(/[\r\n\t]+/g, ' ').trim();
  }

  /**
   * 백엔드 camelCase 보안 로그 이벤트와 세부 키워드를 사용자 친화적인 번역 문구로 변환합니다.
   * 사전에 없는 알 수 없는 이벤트나 커스텀 텍스트는 제어문자/개행만 정제하여 안전하게 그대로 표시합니다.
   */
  function formatEvent(event, detail, customT) {
    const t = makeTranslator(customT);
    const rawEv = singleLine(event);
    const rawDet = singleLine(detail);
    const hasEvent = Object.prototype.hasOwnProperty.call(EVENT_LABELS, rawEv);
    const evText = hasEvent ? singleLine(t(EVENT_LABELS[rawEv])) : rawEv;
    let detText = rawDet;
    if (hasEvent && rawDet && Object.prototype.hasOwnProperty.call(DETAIL_LABELS, rawDet)) {
      detText = singleLine(t(DETAIL_LABELS[rawDet]));
    }
    return [evText, detText].filter(Boolean).join(' · ');
  }

  function resolveEntrySub(entry, t) {
    const rawSub = singleLine(entry.sub || entry.summary || '');
    if (rawSub) {
      if (Object.prototype.hasOwnProperty.call(EVENT_LABELS, rawSub)) {
        return formatEvent(rawSub, '', t);
      }
      const sep = rawSub.indexOf(' · ');
      if (sep > 0) {
        const head = rawSub.slice(0, sep).trim();
        if (Object.prototype.hasOwnProperty.call(EVENT_LABELS, head)) {
          return formatEvent(head, rawSub.slice(sep + 3).trim(), t);
        }
      }
      return rawSub;
    }
    if (entry.event != null || entry.detail != null) {
      return formatEvent(entry.event, entry.detail, t);
    }
    return '';
  }

  function safeDisplay(value) {
    if (typeof TD.safeDisplay === 'function') return TD.safeDisplay(value);
    return String(value == null ? '' : value).replace(
      /[\x00-\x08\x0b\x0c\x0e-\x1f\x7f-\x9f\u061c\u200e\u200f\u202a-\u202e\u2066-\u2069]/g,
      ''
    );
  }

  function makeTranslator(customT) {
    if (typeof customT === 'function') return customT;
    if (typeof TD.t === 'function') return TD.t;
    return function fallbackT(src, vars) {
      const s = String(src == null ? '' : src);
      if (!vars) return s;
      return s.replace(/\{(\w+)\}/g, (m, k) =>
        Object.prototype.hasOwnProperty.call(vars, k) && vars[k] != null ? String(vars[k]) : m
      );
    };
  }

  function el(tag, props, children) {
    if (typeof TD.h === 'function') return TD.h(tag, props, children);
    const node = document.createElement(tag);
    const p = props || {};
    if (p.class) node.className = p.class;
    if (p.text != null) node.textContent = safeDisplay(p.text);
    if (p.id) node.id = p.id;
    if (p.type) node.type = p.type;
    if (p.attrs) {
      for (const [k, v] of Object.entries(p.attrs)) {
        if (v === false || v == null) continue;
        node.setAttribute(k, v === true ? '' : safeDisplay(v));
      }
    }
    if (p.data) {
      for (const [k, v] of Object.entries(p.data)) {
        node.dataset[k] = safeDisplay(v);
      }
    }
    if (p.on) {
      for (const [k, fn] of Object.entries(p.on)) node.addEventListener(k, fn);
    }
    if (p.hidden) node.hidden = true;
    if (p.disabled) node.disabled = true;
    if (children) {
      for (const c of [].concat(children)) {
        if (c == null || c === false) continue;
        node.append(c instanceof Node ? c : document.createTextNode(safeDisplay(c)));
      }
    }
    return node;
  }

  function icon(name, sm) {
    if (typeof TD.icon === 'function') return TD.icon(name, sm);
    return el('span', {
      class: 'ico i-' + name + (sm === true ? ' sm' : sm ? ' ' + sm : ''),
      attrs: { 'aria-hidden': 'true' },
    });
  }

  /**
   * IPv4 가운데 옥텟을 마스킹합니다 (100.72.14.8 -> 100.***.***.8).
   * revealed === true 이면 원본을 그대로 반환합니다.
   */
  function maskIp(ip, revealed) {
    if (ip == null) return '';
    const raw = safeDisplay(ip).trim();
    if (!raw) return '';
    if (revealed === true) return raw;

    const m4 = IPV4_RE.exec(raw);
    if (m4) {
      const octets = [Number(m4[1]), Number(m4[2]), Number(m4[3]), Number(m4[4])];
      if (octets.every((n) => Number.isInteger(n) && n >= 0 && n <= 255)) {
        return `${octets[0]}.***.***.${octets[3]}${m4[5] || ''}`;
      }
    }

    // IPv6 주소인 경우 앞·뒤 그룹만 남기고 가운데를 마스킹
    const bracketed = /^\[([0-9a-fA-F:]+)\](:\d+)?$/.exec(raw);
    const v6Body = bracketed ? bracketed[1] : raw;
    const v6Port = bracketed ? (bracketed[2] || '') : '';
    if (v6Body.includes(':') && /^[0-9a-fA-F:]+$/.test(v6Body)) {
      const parts = v6Body.split(':').filter(Boolean);
      if (parts.length >= 2) {
        const masked = `${parts[0]}:****:${parts[parts.length - 1]}`;
        return bracketed ? `[${masked}]${v6Port}` : masked;
      }
    }

    return raw;
  }

  function sanitizeDiagLine(value) {
    return safeDisplay(value)
      .replace(/[\r\n\t]+/g, ' ')
      .replace(DIAG_ENV_PATH_RE, '<path>')
      .replace(DIAG_WIN_PATH_RE, '<path>')
      .replace(DIAG_IPV4_RE, '<ip>')
      .trim();
  }

  /**
   * 진단 항목 목록을 개인정보·경로·IP가 제외된 읽기 쉬운 .txt 요약으로 변환합니다.
   */
  function formatDiagExport(diags, opts) {
    const o = opts || {};
    const t = makeTranslator(o.t);
    const version = safeDisplay(o.version || '1.4.1').replace(/[\r\n]+/g, '').trim() || '1.4.1';
    const list = Array.isArray(diags) ? diags : [];
    const lines = [
      t('# TailnetDesk 진단 요약 (v{version})', { version }),
      t('# 제외됨: 개인정보, 경로, IP, PIN, 클립보드'),
    ];
    if (o.generatedAt) {
      lines.push(t('# 생성 시각: {at}', { at: sanitizeDiagLine(o.generatedAt) }));
    }
    lines.push('');
    if (!list.length) {
      lines.push(t('# 기록된 진단 항목이 없습니다.'));
    } else {
      for (const item of list) {
        if (!item) continue;
        const when = sanitizeDiagLine(item.time || item.timestamp || '-');
        const payload = sanitizeDiagLine(item.code || item.detail || item.title || '');
        if (!payload) continue;
        lines.push(`[${when}] ${payload}`);
      }
    }
    return lines.join('\n');
  }

  function triggerLocalTextDownload(content, filename) {
    if (typeof Blob === 'undefined' || typeof URL === 'undefined' || typeof document === 'undefined') {
      return false;
    }
    const blob = new Blob([content], { type: 'text/plain;charset=utf-8' });
    const url = URL.createObjectURL(blob);
    const a = document.createElement('a');
    a.href = url;
    a.download = filename;
    a.hidden = true;
    document.body.append(a);
    try {
      a.click();
    } finally {
      a.remove();
      setTimeout(() => URL.revokeObjectURL(url), 1000);
    }
    return true;
  }

  function errorText(e) {
    if (TD.ipc && typeof TD.ipc.errText === 'function') return TD.ipc.errText(e);
    return String((e && e.message) || e);
  }

  function openExportModal({ text, filename, onSave, t }) {
    const tr = makeTranslator(t);
    const body = el('div', { class: 'dlg-b' }, [
      el('div', { class: 'sr-export-note' }, [
        el('span', { text: tr('개인정보·경로·IP 제외됨') }),
      ]),
      el('pre', { class: 'sr-export-pre mono', text }),
    ]);

    const errEl = el('p', { class: 'sr-confirm-warn', hidden: true, attrs: { role: 'alert' } });
    body.append(errEl);

    let saving = false;
    let dlg = null;
    const closeModal = (reason) => {
      if (dlg) dlg.close(reason);
    };

    const saveBtn = el('button', {
      class: 'btn dlg primary',
      type: 'button',
      text: tr('파일로 저장'),
      on: {
        click: async () => {
          if (saving) return;
          saving = true;
          saveBtn.disabled = true;
          saveBtn.setAttribute('aria-busy', 'true');
          errEl.hidden = true;
          errEl.textContent = '';
          try {
            if (typeof onSave === 'function') {
              await onSave(text, filename);
            } else {
              triggerLocalTextDownload(text, filename);
            }
            closeModal('saved');
          } catch (e) {
            errEl.textContent = errorText(e);
            errEl.hidden = false;
          } finally {
            saving = false;
            if (saveBtn.isConnected) {
              saveBtn.disabled = false;
              saveBtn.removeAttribute('aria-busy');
            }
          }
        },
      },
    });

    const foot = el('div', { class: 'dlg-f' }, [
      el('button', {
        class: 'btn dlg ghost',
        type: 'button',
        text: tr('취소'),
        on: { click: () => closeModal('cancel') },
      }),
      saveBtn,
    ]);

    dlg = openShell({
      title: tr('진단 요약 저장 (.txt)'),
      size: 'md',
      cls: 'sr-export-modal',
      body,
      foot,
      initialFocus: saveBtn,
      t: tr,
    });
    return dlg;
  }

  /* ---------- v1.3.1 PC별 그룹화 (3-벤더 합의안) ---------- */
  function entryPeerId(entry) {
    return entry && entry.peerId != null ? String(entry.peerId) : '';
  }

  function entryIp(entry) {
    return safeDisplay((entry && (entry.ip || entry.peerIp)) || '').trim();
  }

  function entryFirstStamp(entry) {
    const ts = Number(entry && entry.tsUnix);
    return Number.isFinite(ts) ? ts : 0;
  }

  // 병합된 경고 항목은 lastSeenUnix 가 최신 시각입니다 (없으면 tsUnix).
  function entryStamp(entry) {
    const last = Number(entry && entry.lastSeenUnix);
    if (Number.isFinite(last) && last > 0) return last;
    return entryFirstStamp(entry);
  }

  function compareIdsDesc(a, b) {
    const hasA = a != null && a !== '';
    const hasB = b != null && b !== '';
    if (!hasA || !hasB) return 0;
    const na = Number(a);
    const nb = Number(b);
    if (Number.isFinite(na) && Number.isFinite(nb)) return nb - na;
    const sa = String(a);
    const sb = String(b);
    return sa === sb ? 0 : sa < sb ? 1 : -1;
  }

  function compareNewestFirst(a, b) {
    return (entryStamp(b) - entryStamp(a))
      || (entryFirstStamp(b) - entryFirstStamp(a))
      || compareIdsDesc(a.id, b.id);
  }

  // 한 기록이 대표하는 시도 횟수 (60초 반복 병합된 경고는 count > 1)
  function entryAttempts(entry) {
    const n = Number(entry && entry.count);
    if (Number.isFinite(n) && n >= 1) return Math.floor(n);
    const m = /(\d+)/.exec(String((entry && entry.dup) || ''));
    return m ? Math.max(1, Number(m[1])) : 1;
  }

  /**
   * 한 탭의 기록을 비어 있지 않은 peerId 기준으로만 묶습니다 (이름·IP 로는 절대 묶지 않음).
   * peerId 가 빈 로컬 정책 기록은 묶지 않고 개별 행으로 남기며, 전체는 최신 시각 내림차순입니다.
   * 반환 항목: { peerId, grouped, entries(최신순), latest, entryCount, totalCount, distinctIps, ipChanged, primaryIp }
   */
  function groupEntriesByPeer(list) {
    const src = Array.isArray(list) ? list.filter(Boolean) : [];
    const byPeer = new Map();
    const buckets = [];
    for (const entry of src) {
      const peerId = entryPeerId(entry);
      if (!peerId) {
        buckets.push({ peerId: '', grouped: false, entries: [entry] });
        continue;
      }
      let bucket = byPeer.get(peerId);
      if (!bucket) {
        bucket = { peerId, grouped: true, entries: [] };
        byPeer.set(peerId, bucket);
        buckets.push(bucket);
      }
      bucket.entries.push(entry);
    }
    const groups = buckets.map((bucket) => {
      const entries = bucket.entries.slice().sort(compareNewestFirst);
      const distinctIps = [];
      let totalCount = 0;
      for (const entry of entries) {
        totalCount += entryAttempts(entry);
        const ip = entryIp(entry);
        if (ip && !distinctIps.includes(ip)) distinctIps.push(ip);
      }
      return {
        peerId: bucket.peerId,
        grouped: bucket.grouped,
        entries,
        latest: entries[0],
        entryCount: entries.length,
        totalCount,
        distinctIps,
        ipChanged: distinctIps.length > 1,
        primaryIp: distinctIps[0] || '',
      };
    });
    return groups.sort((a, b) =>
      (entryStamp(b.latest) - entryStamp(a.latest)) || compareIdsDesc(a.latest.id, b.latest.id)
    );
  }

  function shortPeerId(peerId) {
    const id = safeDisplay(peerId);
    return id.length > 10 ? id.slice(0, 8) + '…' : id;
  }

  /* ---------- 대화상자 셸: TD.dialog 우선, 미로드(단독 실행)면 동일 구조 폴백 ---------- */
  const fallbackShells = [];

  function openShell(o) {
    const tr = makeTranslator(o.t);
    if (typeof TD.dialog === 'function') {
      return TD.dialog({
        title: o.title,
        size: o.size || 'md',
        class: o.cls,
        body: o.body,
        foot: o.foot,
        initialFocus: o.initialFocus,
        onClose: o.onClose,
      });
    }

    let shell = null;
    let closed = false;
    const closeX = el('button', {
      class: 'ib dlg-x',
      type: 'button',
      attrs: { 'aria-label': tr('닫기') },
      on: { click: () => shell.close('close') },
    }, [icon('close')]);
    const titleEl = el('h2', { text: o.title });
    const box = el('div', {
      class: 'dlg ' + (o.size || 'md') + (o.cls ? ' ' + o.cls : ''),
      attrs: { role: 'dialog', 'aria-modal': 'true', 'aria-label': o.title },
    }, [
      el('div', { class: 'dlg-h' }, [titleEl, closeX]),
      o.body,
      o.foot,
    ]);
    const back = el('div', { class: 'dlg-back' }, [box]);
    const onKey = (e) => {
      if (e.key !== 'Escape') return;
      while (fallbackShells.length && !fallbackShells[fallbackShells.length - 1].back.isConnected) {
        fallbackShells.pop();
      }
      // 겹친 대화상자는 맨 위 하나만 닫는다
      if (fallbackShells[fallbackShells.length - 1] === shell) shell.close('escape');
    };
    back.addEventListener('mousedown', (e) => {
      if (e.target === back) shell.close('backdrop');
    });
    document.addEventListener('keydown', onKey);
    document.body.append(back);
    shell = {
      el: box,
      back,
      titleEl,
      close: (reason) => {
        if (closed) return;
        closed = true;
        document.removeEventListener('keydown', onKey);
        if (back.isConnected) back.remove();
        const i = fallbackShells.indexOf(shell);
        if (i >= 0) fallbackShells.splice(i, 1);
        if (typeof o.onClose === 'function') o.onClose(reason);
      },
    };
    fallbackShells.push(shell);
    if (o.initialFocus && typeof o.initialFocus.focus === 'function') o.initialFocus.focus();
    return shell;
  }

  function toStringSet(value) {
    const out = new Set();
    if (value instanceof Set || Array.isArray(value)) {
      for (const v of value) {
        if (v != null && v !== '') out.add(String(v));
      }
    }
    return out;
  }

  function normalizeState(input) {
    const s = input || {};
    const tab = VALID_TABS.has(s.tab) ? s.tab : 'access';
    const blockedSet = new Set();
    if (s.blockedPeers instanceof Set) {
      for (const p of s.blockedPeers) blockedSet.add(String(p));
    } else if (Array.isArray(s.blockedPeers)) {
      for (const p of s.blockedPeers) blockedSet.add(String(p));
    }
    return {
      tab,
      viewMode: s.viewMode === 'timeline' ? 'timeline' : 'grouped',
      activePeers: toStringSet(s.activePeers),
      showIp: Boolean(s.showIp),
      expandedId: s.expandedId != null ? String(s.expandedId) : null,
      access: Array.isArray(s.access) ? s.access : [],
      alerts: Array.isArray(s.alerts) ? s.alerts : [],
      diags: Array.isArray(s.diags) ? s.diags : [],
      blockedPeers: blockedSet,
      accessCap: Number.isFinite(s.accessCap) ? s.accessCap : 30,
      // 접속 기록과 정책 변경 기록은 따로 보관됨 (접속 30 + 정책 20) — 푸터가 "35/30건"처럼 넘쳐 보이지 않게 분리 표기
      policyCap: Number.isFinite(s.policyCap) ? s.policyCap : 20,
      alertsCap: Number.isFinite(s.alertsCap) ? s.alertsCap : 20,
      retentionDays: Number.isFinite(s.retentionDays) ? s.retentionDays : 14,
      diagSizeLabel: s.diagSizeLabel ? safeDisplay(s.diagSizeLabel) : '',
      gpuHealthy: typeof s.gpuHealthy === 'boolean' ? s.gpuHealthy : null, // null: 알 수 없음
      // 'ready' | 'loading' | 'failed' — 읽지 못한 기록을 '없음'으로 보이지 않기 위해 구별
      logStatus: s.logStatus || 'ready',
      diagStatus: s.diagStatus || 'ready',
      logError: s.logError ? safeDisplay(s.logError) : '',
      diagError: s.diagError ? safeDisplay(s.diagError) : '',
      error: s.error ? safeDisplay(s.error) : '',
      busy: s.busy && typeof s.busy === 'object' ? s.busy : {},
      version: s.version || '1.4.1',
      showTitle: s.showTitle !== false,
    };
  }

  function safeTone(tone) {
    return VALID_TONES.has(tone) ? tone : '';
  }

  function isEntryBlocked(entry, blockedSet) {
    if (typeof entry.blocked === 'boolean') return entry.blocked;
    const key = entry.peerId != null ? String(entry.peerId) : entry.peer != null ? String(entry.peer) : '';
    return !!key && blockedSet.has(key);
  }

  /**
   * 1안 보안 기록 패널을 container 안에 렌더링합니다.
   * 반환 컨트롤러: { el, update(nextState), getState(), destroy() }
   */
  function renderPanel(options) {
    const opts = options || {};
    const container = opts.container || null;
    const actions = opts.actions || {};
    const t = makeTranslator(opts.t);

    let st = normalizeState(opts.state);
    let activeExportModal = null;
    let activePeerModal = null;
    let activeConfirm = null;
    let exportLoading = false;
    let destroyed = false;
    let lastViewKey = '';
    const rootEl = el('section', {
      class: 'sr-panel',
      attrs: { 'aria-label': t('보안 기록') },
    });

    const known = (list, status) => (list.length || status === 'ready' ? list.length : '–');

    function buildTabs() {
      const defs = [
        { id: 'access', label: t('접속 · 정책'), count: known(st.access, st.logStatus) },
        { id: 'alerts', label: t('실패 · 차단'), count: known(st.alerts, st.logStatus) },
        { id: 'diag', label: t('진단'), count: known(st.diags, st.diagStatus) },
      ];
      const buttons = defs.map((d) => {
        const selected = st.tab === d.id;
        return el('button', {
          type: 'button',
          data: { tab: d.id, fk: 'tab:' + d.id },
          attrs: {
            role: 'tab',
            'aria-selected': String(selected),
            'aria-pressed': String(selected),
            tabindex: selected ? '0' : '-1',
          },
          on: {
            click: () => pickTab(d.id),
            keydown: (e) => {
              const idx = defs.findIndex((x) => x.id === d.id);
              let nextIdx = -1;
              if (e.key === 'ArrowRight') nextIdx = (idx + 1) % defs.length;
              else if (e.key === 'ArrowLeft') nextIdx = (idx + defs.length - 1) % defs.length;
              else if (e.key === 'Home') nextIdx = 0;
              else if (e.key === 'End') nextIdx = defs.length - 1;
              if (nextIdx < 0) return;
              e.preventDefault();
              const targetId = defs[nextIdx].id;
              pickTab(targetId);
              const focusBtn = rootEl.querySelector(`.sr-tabs button[data-tab="${targetId}"]`);
              if (focusBtn) focusBtn.focus();
            },
          },
        }, [
          el('span', { text: d.label }),
          el('span', { class: 'sr-cnt mono', text: String(d.count) }),
        ]);
      });
      return el('div', {
        class: 'seg sr-tabs',
        attrs: { role: 'tablist', 'aria-label': t('보안 기록 분류') },
      }, buttons);
    }

    function pickTab(nextTab) {
      if (!VALID_TABS.has(nextTab) || nextTab === st.tab) return;
      st.tab = nextTab;
      actions.onTabChange?.(nextTab);
      draw();
    }

    function toggleIp() {
      const next = !st.showIp;
      st.showIp = next;
      if (typeof actions.onToggleIp === 'function') actions.onToggleIp(next);
      draw();
    }

    function toggleDiag(id) {
      const next = st.expandedId === id ? null : id;
      st.expandedId = next;
      if (typeof actions.onToggleDiag === 'function') actions.onToggleDiag(next);
      draw();
    }

    function pickView(nextMode) {
      if ((nextMode !== 'grouped' && nextMode !== 'timeline') || nextMode === st.viewMode) return;
      st.viewMode = nextMode;
      if (typeof actions.onViewModeChange === 'function') actions.onViewModeChange(nextMode);
      draw();
    }

    function listForTab(tab) {
      return tab === 'alerts' ? st.alerts : st.access;
    }

    function peerLabel(entry) {
      return safeDisplay(entry.peer || entry.peerName || entry.peerId || '-');
    }

    function blockKeyOf(entry) {
      return entry.peerId != null ? String(entry.peerId) : peerLabel(entry);
    }

    function canBlockEntry(entry) {
      return entry.blockable !== false && Boolean(blockKeyOf(entry)) && entryIp(entry) !== '127.0.0.1';
    }

    function isBlockBusy(entry) {
      return Boolean(st.busy.blockPeer && st.busy.blockPeer === blockKeyOf(entry));
    }

    // 차단은 되돌릴 수 있지만 연결 중인 세션을 끊으므로 항상 한 번 확인합니다.
    function openBlockConfirm(entry) {
      if (activeConfirm) return;
      const peerText = peerLabel(entry);
      const peerId = entryPeerId(entry);
      const isLiveNow = () => Boolean(entry.activeSession)
        || (Boolean(peerId) && (
          st.activePeers.has(peerId)
          || (typeof actions.isPeerActive === 'function' && Boolean(actions.isPeerActive(peerId)))
        ));
      const warnText = () => (typeof actions.isConnectionUnchecked === 'function' && actions.isConnectionUnchecked()
        ? t('이 PC가 아직 연결되어 있다면 그 원격 세션이 즉시 종료됩니다.')
        : t('현재 연결 중인 원격 세션이 즉시 종료됩니다.'));
      let warnShown = isLiveNow();
      let warnEl = warnShown
        ? el('p', {
            class: 'sr-confirm-warn',
            attrs: { role: 'alert' },
            text: warnText(),
          })
        : null;
      const body = el('div', { class: 'dlg-b' }, [
        el('p', { class: 'lede', text: t('{peer}의 원격 접속 요청을 더 이상 받지 않습니다.', { peer: peerText }) }),
        warnEl,
      ]);
      const syncWarn = () => {
        const live = isLiveNow();
        if (live && !warnEl) {
          warnEl = el('p', {
            class: 'sr-confirm-warn',
            attrs: { role: 'alert' },
            text: warnText(),
          });
          body.append(warnEl);
          warnShown = true;
        } else if (live) {
          const text = warnText();
          if (warnEl.textContent !== text) warnEl.textContent = text;
        } else if (!live && warnEl) {
          warnEl.remove();
          warnEl = null;
          warnShown = false;
        }
        return live;
      };
      let shell = null;
      const cancelBtn = el('button', {
        class: 'btn dlg ghost',
        type: 'button',
        text: t('취소'),
        on: { click: () => shell.close('cancel') },
      });
      const okBtn = el('button', {
        class: 'btn dlg danger sr-confirm-ok',
        type: 'button',
        text: t('차단'),
        on: {
          click: () => {
            // 확인창을 열어 둔 사이 해당 PC가 연결되었으면 즉시 끊기지 않도록 경고를 먼저 표시
            const wasShown = warnShown;
            if (syncWarn() && !wasShown) return;
            actions.onToggleBlock(entry, true);
            shell.close('confirm');
          },
        },
      });
      shell = openShell({
        title: t('이 PC를 차단할까요?'),
        size: 'sm',
        cls: 'sr-confirm',
        body,
        foot: el('div', { class: 'dlg-f' }, [cancelBtn, okBtn]),
        initialFocus: cancelBtn,
        onClose: () => { activeConfirm = null; },
        t,
      });
      shell.refresh = syncWarn;
      activeConfirm = shell;
    }

    // 접속·정책·알림 기록은 한 저장소에 있어 한꺼번에 지워지고 되돌릴 수 없습니다.
    function openClearConfirm() {
      if (activeConfirm) return;
      let shell = null;
      const cancelBtn = el('button', {
        class: 'btn dlg ghost',
        type: 'button',
        text: t('취소'),
        on: { click: () => shell.close('cancel') },
      });
      const okBtn = el('button', {
        class: 'btn dlg danger sr-confirm-ok',
        type: 'button',
        text: t('기록 비우기'),
        on: {
          click: () => {
            actions.onClear();
            shell.close('confirm');
          },
        },
      });
      shell = openShell({
        title: t('기록을 모두 지울까요?'),
        size: 'sm',
        cls: 'sr-confirm sr-clear-confirm',
        body: el('div', { class: 'dlg-b' }, [
          el('p', { class: 'lede', text: t('접속 기록, 정책 변경 기록, 보안 알림이 모두 지워집니다.') }),
          el('p', { class: 'sr-confirm-warn', text: t('지운 기록은 되돌릴 수 없습니다.') }),
        ]),
        foot: el('div', { class: 'dlg-f' }, [cancelBtn, okBtn]),
        initialFocus: cancelBtn,
        onClose: () => { activeConfirm = null; },
        t,
      });
      activeConfirm = shell;
    }

    /**
     * PC 타임라인 모달: 한 peerId 의 현재 탭 기록을 최신순 원본 그대로 보여 줍니다.
     * update() 로는 닫히지 않고 내용·차단 상태만 제자리에서 갱신됩니다.
     */
    function openPeerModal(peerId, seedEntry) {
      if (!peerId) return;
      if (activePeerModal) {
        if (activePeerModal.peerId === peerId) return;
        activePeerModal.shell.close('replace');
      }
      const tab = st.tab === 'alerts' ? 'alerts' : 'access';
      const modal = { peerId, tab, shell: null, current: null, refresh: null };
      const metaEl = el('div', { class: 'sr-modal-meta' });
      const listEl = el('div', { class: 'sr-modal-list' });
      const blockBtn = el('button', {
        class: 'btn dlg ghost lead sr-modal-block',
        type: 'button',
        on: {
          click: () => {
            const cur = modal.current;
            if (!cur || !cur.entry) return;
            if (cur.blocked) actions.onToggleBlock(cur.entry, false);
            else openBlockConfirm(cur.entry);
          },
        },
      });
      const closeBtn = el('button', {
        class: 'btn dlg sr-modal-close',
        type: 'button',
        on: { click: () => modal.shell.close('close') },
      });
      let seed = seedEntry || null;

      modal.refresh = () => {
        const group = groupEntriesByPeer(listForTab(tab)).find((g) => g.grouped && g.peerId === peerId) || null;
        if (group) seed = group.latest;
        const latest = seed;
        const peerText = latest ? peerLabel(latest) : safeDisplay(peerId);
        const entries = group ? group.entries : [];
        const blocked = latest ? isEntryBlocked(latest, st.blockedPeers) : st.blockedPeers.has(peerId);
        const busy = latest ? isBlockBusy(latest) : false;
        modal.current = { entry: latest, blocked };
        if (modal.shell && modal.shell.titleEl) modal.shell.titleEl.textContent = peerText;

        const ipList = group ? group.distinctIps : (latest && entryIp(latest) ? [entryIp(latest)] : []);
        metaEl.replaceChildren(...[
          ipList.length ? el('span', { class: 'sr-modal-ip mono', text: maskIp(ipList[0], st.showIp) }) : null,
          el('span', { class: 'sr-peer-id mono', text: shortPeerId(peerId) }),
          ipList.length > 1
            ? el('span', {
                class: 'sr-ip-changed',
                text: t('IP 변경'),
                attrs: { 'data-tip': ipList.map((ip) => maskIp(ip, st.showIp)).join(' · ') },
              })
            : null,
          blocked ? el('span', { class: 'sr-blocked-badge', text: t('차단됨') }) : null,
          el('span', {
            class: 'sr-modal-cap',
            text: t('보관된 기록 {n}건 · 최근 {days}일', { n: entries.length, days: st.retentionDays }),
          }),
        ].filter(Boolean));

        const keepTop = Number(listEl.scrollTop) || 0;
        listEl.setAttribute('role', entries.length ? 'list' : 'note');
        listEl.replaceChildren(...(entries.length
          ? entries.map((entry) => {
              const tone = safeTone(entry.tone);
              const label = resolveEntrySub(entry, t);
              const attempts = entryAttempts(entry);
              const ip = entryIp(entry);
              return el('div', { class: 'sr-modal-row', attrs: { role: 'listitem' } }, [
                el('span', { class: 'sr-modal-time mono', text: safeDisplay(entry.detailTime || entry.time || '') }),
                el('span', { class: 'dot' + (tone ? ' ' + tone : ''), attrs: { 'aria-hidden': 'true' } }),
                el('div', { class: 'sr-modal-ev' }, [
                  el('span', { class: 'ell', text: label, attrs: label.length > 36 ? { 'data-tip': label } : null }),
                  attempts > 1 ? el('span', { class: 'sr-dup mono', text: '×' + attempts }) : null,
                ]),
                ip ? el('span', { class: 'sr-ip mono', text: maskIp(ip, st.showIp) }) : el('span'),
              ]);
            })
          : [el('div', { class: 'sr-modal-empty', text: t('보관된 기록이 없습니다.') })]));
        if (keepTop > 0) listEl.scrollTop = keepTop;

        blockBtn.textContent = blocked ? t('차단 해제') : t('이 PC 차단');
        blockBtn.classList.toggle('danger', !blocked);
        blockBtn.hidden = !(latest && canBlockEntry(latest));
        blockBtn.disabled = busy;
        if (busy) blockBtn.setAttribute('aria-busy', 'true');
        else blockBtn.removeAttribute('aria-busy');
        blockBtn.dataset.state = blocked ? 'blocked' : 'open';
        closeBtn.textContent = t('닫기');
        return peerText;
      };

      const title = modal.refresh();
      modal.shell = openShell({
        title,
        size: 'md',
        cls: 'sr-peer-modal',
        body: el('div', { class: 'dlg-b' }, [metaEl, listEl]),
        foot: el('div', { class: 'dlg-f' }, [blockBtn, closeBtn]),
        initialFocus: closeBtn,
        onClose: () => {
          if (activePeerModal === modal) activePeerModal = null;
        },
        t,
      });
      activePeerModal = modal;
    }

    // 실패·차단 탭 전용: 행 본문과 분리된 형제 요소 (버튼 안에 버튼을 넣지 않음)
    function buildBlockControl(entry, peerText, hasPeerId) {
      if (!canBlockEntry(entry)) return null;
      const blocked = isEntryBlocked(entry, st.blockedPeers);
      if (blocked && hasPeerId) {
        return el('span', { class: 'sr-blocked-badge', text: t('차단됨') });
      }
      const key = blockKeyOf(entry);
      const busy = isBlockBusy(entry);
      return el('button', {
        class: 'btn sm ghost sr-blk-btn' + (blocked ? '' : ' danger'),
        type: 'button',
        disabled: busy,
        data: { blk: key, fk: 'blk:' + key },
        attrs: {
          'aria-label': blocked ? t('{peer} 수신 차단 해제', { peer: peerText }) : t('{peer} 수신 차단', { peer: peerText }),
          'aria-busy': busy ? 'true' : null,
        },
        text: blocked ? t('차단 해제') : t('차단'),
        on: {
          click: (e) => {
            if (e && typeof e.stopPropagation === 'function') e.stopPropagation();
            if (blocked) actions.onToggleBlock(entry, false);
            else openBlockConfirm(entry);
          },
        },
      });
    }

    function buildRow(r) {
      const entry = r.entry;
      const peerText = peerLabel(entry);
      const tone = safeTone(entry.tone);
      const dot = el('span', { class: 'dot' + (tone ? ' ' + tone : ''), attrs: { 'aria-hidden': 'true' } });
      const main = el('div', { class: 'sr-row-main' }, [
        el('div', { class: 'sr-row-t' }, [
          el('span', { class: 'ell sr-peer', text: peerText, attrs: peerText.length > 24 ? { 'data-tip': peerText } : null }),
          r.dupText ? el('span', { class: 'sr-dup mono' + (r.isAlerts ? '' : ' is-quiet'), text: r.dupText }) : null,
          r.ipChanged ? el('span', { class: 'sr-ip-changed', text: t('IP 변경') }) : null,
          r.ipText ? el('span', { class: 'sr-ip mono', text: r.ipText }) : null,
        ]),
        r.subText ? el('div', { class: 'sr-row-sub', text: r.subText, attrs: r.subText.length > 42 ? { 'data-tip': r.subText } : null }) : null,
      ]);
      const timeEl = el('span', { class: 'sr-time mono', text: r.timeText });
      const blockCtl = r.isAlerts ? buildBlockControl(entry, peerText, Boolean(r.peerId)) : null;

      // peerId 가 없는 로컬 정책 기록(이 PC)은 모달이 없는 평면 행
      if (!r.peerId) {
        return el('div', {
          class: 'sr-row',
          data: { idx: String(r.idx) },
          attrs: { role: 'listitem' },
        }, [dot, main, el('div', { class: 'sr-row-r' }, [timeEl, blockCtl])]);
      }

      const open = () => openPeerModal(r.peerId, entry);
      const hit = el('div', {
        class: 'sr-row-hit',
        data: { peer: r.peerId, fk: 'hit:' + r.focusKey },
        attrs: { role: 'button', tabindex: '0', 'aria-haspopup': 'dialog' },
        on: {
          click: open,
          keydown: (e) => {
            if (e.key === 'Enter' || e.key === ' ') {
              e.preventDefault();
              open();
            }
          },
        },
      }, [
        dot,
        main,
        el('div', { class: 'sr-row-r' }, [
          timeEl,
          el('span', { class: 'sr-chev', text: '›', attrs: { 'aria-hidden': 'true' } }),
        ]),
      ]);
      return el('div', {
        class: 'sr-row is-link',
        data: { idx: String(r.idx), peer: r.peerId },
        attrs: { role: 'listitem' },
      }, [hit, blockCtl ? el('div', { class: 'sr-row-acts' }, [blockCtl]) : null]);
    }

    const unread = (status, failed) => [el('div', { class: 'sr-empty', text: status === 'failed' ? failed : t('불러오는 중') })];

    function buildAccessOrAlertRows(list, isAlerts) {
      if (!list.length && st.logStatus !== 'ready') return unread(st.logStatus, t('보안 기록을 불러오지 못했습니다'));
      if (!list.length) {
        return [el('div', {
          class: 'sr-empty',
          text: isAlerts
            ? t('최근 {days}일간 실패·차단 시도가 없습니다.', { days: st.retentionDays })
            : t('최근 {days}일간 접속·정책 기록이 없습니다.', { days: st.retentionDays }),
        })];
      }

      // 시간순: 기록 1건 = 1행, IP 는 항상 표시하되 [IP 표시] 전에는 마스킹
      if (st.viewMode === 'timeline') {
        return list.filter(Boolean).slice().sort(compareNewestFirst).map((entry, idx) => {
          const ip = entryIp(entry);
          const attempts = entryAttempts(entry);
          const peerId = entryPeerId(entry);
          return buildRow({
            entry,
            idx,
            peerId,
            focusKey: peerId + ':' + (entry.id != null ? entry.id : idx),
            isAlerts,
            ipText: ip ? maskIp(ip, st.showIp) : '',
            dupText: attempts > 1 ? '×' + attempts : '',
            ipChanged: false,
            subText: resolveEntrySub(entry, t),
            timeText: safeDisplay(entry.time || ''),
          });
        });
      }

      // PC별(기본): peerId 묶음 1행, 접힌 행의 IP 는 [IP 표시] 를 켰을 때만 원본으로 표시
      return groupEntriesByPeer(list).map((group, idx) => {
        const latest = group.latest;
        const multi = group.entryCount > 1;
        const eventText = resolveEntrySub(latest, t);
        return buildRow({
          entry: latest,
          idx,
          peerId: group.grouped ? group.peerId : '',
          focusKey: group.peerId,
          isAlerts,
          ipText: st.showIp && group.primaryIp ? maskIp(group.primaryIp, true) : '',
          dupText: group.totalCount > 1 || multi ? '×' + group.totalCount : '',
          ipChanged: group.ipChanged,
          subText: multi && eventText ? t('최근: {event}', { event: eventText }) : eventText,
          timeText: safeDisplay(latest.time || ''),
        });
      });
    }

    function buildDiagRows() {
      if (!st.diags.length && st.diagStatus !== 'ready') return unread(st.diagStatus, t('진단 항목을 불러오지 못했습니다'));
      if (!st.diags.length) {
        return [el('div', { class: 'sr-empty', text: t('기록된 진단 항목이 없습니다.') })];
      }
      return st.diags.map((d, idx) => {
        const id = d.id != null ? String(d.id) : 'diag-' + idx;
        const expanded = st.expandedId === id;
        const titleText = safeDisplay(d.title || '');
        const subText = safeDisplay(d.sub || '');
        const timeText = safeDisplay(d.time || '');
        const codeText = safeDisplay(d.code || d.detail || '');

        const rowChildren = [
          el('span', { class: 'dot' + (safeTone(d.tone) ? ' ' + safeTone(d.tone) : ''), attrs: { 'aria-hidden': 'true' } }),
          el('div', { class: 'sr-row-main' }, [
            el('div', { class: 'sr-row-t' }, [
              el('span', { class: 'ell', text: titleText }),
            ]),
            subText ? el('div', { class: 'sr-row-sub', text: subText }) : null,
          ]),
          el('div', { class: 'sr-row-r' }, [
            el('span', { class: 'sr-time mono', text: timeText }),
          ]),
        ];
        if (expanded && codeText) {
          rowChildren.push(el('div', { class: 'sr-diag-code mono', text: codeText }));
        }

        return el('div', {
          class: 'sr-row sr-diag-row',
          data: { diag: id },
          attrs: {
            role: 'button',
            tabindex: '0',
            'aria-expanded': String(expanded),
          },
          on: {
            click: () => toggleDiag(id),
            keydown: (e) => {
              if (e.key === 'Enter' || e.key === ' ') {
                e.preventDefault();
                toggleDiag(id);
              }
            },
          },
        }, rowChildren);
      });
    }

    function buildFooter() {
      if (st.tab === 'diag') {
        const parts = [];
        if (st.diagSizeLabel) parts.push(st.diagSizeLabel);
        parts.push(st.gpuHealthy == null ? t('GPU 상태 알 수 없음') : st.gpuHealthy ? t('GPU 정상') : t('GPU 일시 제한'));
        parts.push(t('항목을 누르면 세부 코드가 펼쳐집니다'));
        return el('div', { class: 'sr-foot' }, [
          el('div', { class: 'sr-foot-l' }, [
            el('span', { class: 'dot' + (st.gpuHealthy == null ? '' : st.gpuHealthy ? ' ok' : ' warn'), attrs: { 'aria-hidden': 'true' } }),
            el('span', { class: 'ell', text: parts.join(' · ') }),
          ]),
          el('span', { class: 'sr-foot-r', text: t('읽기 전용') }),
        ]);
      }

      const leftText = st.tab === 'access'
        ? t('보관 {n}건 · 접속 {accessCap} / 정책 {policyCap} 분리 보관 · {days}일 후 자동 만료', {
            n: known(st.access, st.logStatus),
            accessCap: st.accessCap,
            policyCap: st.policyCap,
            days: st.retentionDays,
          })
        : t('실패·차단 {n}/{cap}건 · 60초 반복 자동 병합 · 인증 5회 실패 시 15분 잠금', {
            n: known(st.alerts, st.logStatus),
            cap: st.alertsCap,
          });
      return el('div', { class: 'sr-foot' }, [
        // 좁은 폭에서 말줄임되는 긴 안내문은 툴팁으로 전체를 읽을 수 있게 함
        el('div', { class: 'sr-foot-l', text: leftText, attrs: leftText.length > 34 ? { 'data-tip': leftText } : null }),
        el('span', { class: 'sr-foot-r', text: t('암호화 · 외부 전송 없음') }),
      ]);
    }

    function buildViewSeg(isDiag) {
      const defs = [
        { id: 'grouped', label: t('PC별') },
        { id: 'timeline', label: t('시간순') },
      ];
      return el('div', {
        class: 'seg sr-view-seg',
        hidden: isDiag,
        attrs: { role: 'group', 'aria-label': t('보기 방식') },
      }, defs.map((d) => el('button', {
        type: 'button',
        data: { view: d.id, fk: 'view:' + d.id },
        attrs: { 'aria-pressed': String(st.viewMode === d.id) },
        text: d.label,
        on: { click: () => pickView(d.id) },
      })));
    }

    // draw() 는 패널을 통째로 다시 그리므로, 포커스가 패널 안에 있었다면 같은 컨트롤로 되돌립니다.
    function focusedKey() {
      const active = typeof document !== 'undefined' ? document.activeElement : null;
      if (!active || !active.dataset || !active.dataset.fk) return '';
      if (typeof rootEl.contains === 'function' && !rootEl.contains(active)) return '';
      return String(active.dataset.fk);
    }

    function restoreFocus(key) {
      if (!key || typeof rootEl.querySelectorAll !== 'function') return;
      const nodes = Array.from(rootEl.querySelectorAll('[data-fk]')).filter((n) => n.dataset && typeof n.focus === 'function');
      // [차단] 버튼이 '차단됨' 배지로 바뀌어 사라졌다면 같은 PC 의 행으로 포커스를 넘깁니다.
      const rowKey = key.indexOf('blk:') === 0 ? 'hit:' + key.slice(4) : '';
      const target = nodes.find((n) => n.dataset.fk === key)
        || (rowKey ? nodes.find((n) => n.dataset.fk === rowKey || n.dataset.fk.indexOf(rowKey + ':') === 0) : null);
      if (target) target.focus();
    }

    function draw() {
      const isDiag = st.tab === 'diag';
      const viewKey = st.tab;
      const prevScroll = typeof rootEl.querySelector === 'function' ? rootEl.querySelector('.sr-scroll') : null;
      const keepTop = prevScroll && viewKey === lastViewKey ? Number(prevScroll.scrollTop) || 0 : 0;
      const keepFocus = focusedKey();
      const ipBtn = el('button', {
        class: 'btn ghost sr-btn-ip' + (st.showIp ? ' is-active' : ''),
        type: 'button',
        hidden: isDiag,
        data: { fk: 'ip' },
        attrs: {
          'aria-pressed': String(st.showIp),
          'data-tip': st.showIp ? t('Tailscale IP 다시 숨기기') : t('숨겨진 Tailscale IP 표시'),
          title: st.showIp ? t('Tailscale IP 다시 숨기기') : t('숨겨진 Tailscale IP 표시'),
        },
        on: { click: toggleIp },
      }, [
        el('span', { text: st.showIp ? t('IP 숨김') : t('IP 표시') }),
      ]);

      const clearTip = t('기록 비우기 (관리자 확인 필요)');
      const clearBtn = el('button', {
        class: 'btn ghost danger sr-btn-clear',
        type: 'button',
        // 진단 항목은 이 버튼으로 지워지지 않으므로 진단 탭에서는 숨깁니다.
        hidden: isDiag,
        disabled: Boolean(st.busy.clear),
        attrs: {
          'data-tip': clearTip,
          title: clearTip,
          'aria-label': clearTip,
          'aria-busy': st.busy.clear ? 'true' : null,
        },
        on: {
          click: () => {
            openClearConfirm();
          },
        },
      }, [
        icon('trash', true),
        el('span', { text: t('기록 비우기') }),
      ]);

      // 다른 설정 탭과 같은 12px 그룹 헤더(.set-ghrow + h4.set-gh) — 제목 왼쪽, 보조 버튼 오른쪽, 항상 한 줄
      const headerRow = el('div', { class: 'set-ghrow sr-top' }, [
        st.showTitle ? el('h4', { class: 'set-gh sr-title', text: t('보안 기록') }) : el('span'),
        el('div', { class: 'sr-acts' }, [buildViewSeg(isDiag), ipBtn, clearBtn]),
      ]);

      const exportBtn = el('button', {
        class: 'btn sr-ctx-btn sr-btn-export',
        type: 'button',
        hidden: !isDiag,
        disabled: Boolean(st.busy.export),
        attrs: { 'aria-busy': st.busy.export ? 'true' : null },
        on: {
          click: async () => {
            let summary = '';
            if (typeof actions.onLoadExport === 'function') {
              // 저장되는 파일과 같은 글을 보여 주기 위해 목록에서 다시 만들지 않고 읽어 옵니다.
              if (exportLoading) return;
              exportLoading = true;
              try {
                summary = String((await actions.onLoadExport()) || '');
                st.error = '';
              } catch (e) {
                st.error = errorText(e);
              } finally {
                exportLoading = false;
              }
              if (destroyed) return;
              draw();
              if (st.error) return;
            }
            if (!summary) summary = formatDiagExport(st.diags, { version: st.version, t });
            if (typeof actions.onOpenExport === 'function') {
              actions.onOpenExport(summary);
              return;
            }
            activeExportModal = openExportModal({
              text: summary,
              filename: 'tailnetdesk-diag-summary.txt',
              onSave: actions.onExportSave,
              t,
            });
          },
        },
      }, [
        icon('download', true),
        el('span', { text: t('요약 저장') }),
      ]);

      // 탭 줄 오른쪽 액션은 진단 탭의 [요약 저장] 하나뿐 (기억 철회는 기기 관리 탭에만 둠)
      const tabRow = el('div', { class: 'sr-tab-row' }, [
        buildTabs(),
        exportBtn,
      ]);

      const problem = st.error || (isDiag ? st.diagError : st.logError);
      const errLine = problem
        ? el('div', { class: 'sr-err-line', attrs: { role: 'alert' } }, [
            el('span', { class: 'sr-err-txt', text: problem }),
            el('button', {
              class: 'btn ghost sm',
              type: 'button',
              disabled: Boolean(st.busy.retry),
              text: t('다시 시도'),
              on: {
                click: () => actions.onRetry(),
              },
            }),
          ])
        : null;

      const rows = isDiag
        ? buildDiagRows()
        : buildAccessOrAlertRows(listForTab(st.tab), st.tab === 'alerts');

      const scrollArea = el('div', { class: 'sr-scroll' }, [
        el('div', {
          class: 'set-card sr-card',
          attrs: { role: isDiag ? 'region' : 'list', 'aria-label': isDiag ? t('진단 항목') : t('보안 기록 목록') },
        }, rows),
      ]);

      rootEl.setAttribute('aria-label', t('보안 기록'));
      rootEl.replaceChildren(...[headerRow, tabRow, errLine, scrollArea, buildFooter()].filter(Boolean));

      // 같은 탭 안에서의 갱신은 스크롤 위치를 유지하고, 탭 전환 때만 맨 위로 돌아갑니다.
      scrollArea.scrollTop = keepTop;
      lastViewKey = viewKey;
      restoreFocus(keepFocus);
      if (activePeerModal) activePeerModal.refresh();
      if (activeConfirm && typeof activeConfirm.refresh === 'function') activeConfirm.refresh();
    }

    draw();
    if (container && typeof container.replaceChildren === 'function') {
      container.replaceChildren(rootEl);
    }

    return {
      el: rootEl,
      getState() {
        return {
          tab: st.tab,
          showIp: st.showIp,
          expandedId: st.expandedId,
          viewMode: st.viewMode,
        };
      },
      // 열려 있는 모달(진단 요약·PC 타임라인·차단 확인)은 update() 로 닫지 않습니다.
      // 사용자가 직접 닫거나 destroy() 될 때만 닫힙니다.
      update(nextState) {
        st = normalizeState(Object.assign({}, st, nextState || {}));
        draw();
      },
      destroy() {
        destroyed = true;
        if (activeConfirm) activeConfirm.close('destroy');
        activeConfirm = null;
        if (activePeerModal) activePeerModal.shell.close('destroy');
        activePeerModal = null;
        if (activeExportModal) {
          activeExportModal.close('destroy');
          activeExportModal = null;
        }
        if (rootEl.isConnected) rootEl.remove();
      },
    };
  }

  const api = {
    EVENT_LABELS,
    DETAIL_LABELS,
    maskIp,
    formatEvent,
    formatDiagExport,
    groupEntriesByPeer,
    renderPanel,
  };

  TD.securityRecords = api;

  if (typeof module !== 'undefined' && module.exports) {
    module.exports = api;
  }
})();

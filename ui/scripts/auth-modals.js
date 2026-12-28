/* TailnetDesk v1.3.0 — 오프라인 OTP(TOTP) + 1회용 접속 코드 UI 모듈
 * HTML 문자열 주입 0건 · 인라인 style 0건 · 이모지 0건 · CSP 'self' 완전 준수. */
(function () {
  'use strict';

  const root = typeof window !== 'undefined' ? window : globalThis;
  const TD = (root.TD = root.TD || {});

  const MIN_SECRET_BYTES = 16;

  const UNATTENDED_MODES = Object.freeze([
    Object.freeze({ value: 'PinOnly', label: 'PIN만', requiresPin: true, requiresTotp: false }),
    Object.freeze({ value: 'TotpOnly', label: 'OTP 단독', requiresPin: false, requiresTotp: true }),
    Object.freeze({ value: 'PinAndTotp', label: 'PIN + OTP', requiresPin: true, requiresTotp: true }),
  ]);

  const OTC_TTLS = Object.freeze([
    Object.freeze({ id: '30m', seconds: 1800, minutes: 30, label: '30분', default: false }),
    Object.freeze({ id: '2h', seconds: 7200, minutes: 120, label: '2시간', default: true }),
    Object.freeze({ id: '24h', seconds: 86400, minutes: 1440, label: '24시간', default: false }),
  ]);

  const OTC_PERMS = Object.freeze([
    Object.freeze({ viewOnly: false, label: '원격 제어' }),
    Object.freeze({ viewOnly: true, label: '보기 전용' }),
  ]);

  /* 백엔드 오류는 "[td:코드] 영문" 으로 온다. 원문을 그대로 보여 주지 않는다. */
  function errorText(e, fallback) {
    if (!e) return fallback;
    if (TD.ipc && typeof TD.ipc.errText === 'function') return TD.ipc.errText(e);
    return String(e.message || e);
  }

  /* 처리할 함수가 빠졌으면 된 것처럼 보이지 않게 여기서 멈춤 */
  function needHandler(owner, name) {
    if (typeof owner[name] !== 'function') throw new TypeError(name + ' handler missing');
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
      for (const [k, v] of Object.entries(p.data)) node.dataset[k] = safeDisplay(v);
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

  function badge(text, tone) {
    if (typeof TD.badge === 'function') return TD.badge(text, tone);
    return el('span', { class: 'bdg' + (tone ? ' t-' + tone : '') }, [
      el('span', { class: 'bdg-t', text }),
    ]);
  }

  function normalizePolicy(raw) {
    const key = String(raw || '').replace(/[\s_-]+/g, '').toLowerCase();
    if (key === 'totponly' || key === 'otponly') return 'TotpOnly';
    if (key === 'pinandtotp' || key === 'pinandotp' || key === 'pin+otp') return 'PinAndTotp';
    if (key === 'pinonly') return 'PinOnly';
    return null; // 모르는 방식은 더 약한 방식으로 바꾸지 않음
  }

  function groupBase32(secret) {
    return String(secret || '').replace(/(.{4})(?=.)/g, '$1 ');
  }

  /**
   * RFC 4648 Base32 비밀 키 검증기.
   * 공백·하이픈을 제거하고 대문자로 정규화한 뒤 A-Z2-7 문자셋 및 디코딩 길이 >= 16바이트를 검증합니다.
   */
  function validateBase32Secret(raw) {
    if (typeof raw !== 'string') {
      return { valid: false, normalized: '', formatted: '', byteLength: 0, error: 'Base32 키를 입력하세요' };
    }
    const compact = raw.replace(/[\s-]+/g, '').toUpperCase();
    if (!compact) {
      return { valid: false, normalized: '', formatted: '', byteLength: 0, error: 'Base32 키를 입력하세요' };
    }

    const eqIdx = compact.indexOf('=');
    let body = compact;
    if (eqIdx >= 0) {
      const pad = compact.slice(eqIdx);
      body = compact.slice(0, eqIdx);
      if (!/^=+$/.test(pad) || compact.length % 8 !== 0) {
        return { valid: false, normalized: '', formatted: '', byteLength: 0, error: 'OTP 비밀 키 형식이 올바르지 않습니다 (= 기호 위치 확인)' };
      }
      const validPadForRem = { 0: 0, 2: 6, 4: 4, 5: 3, 7: 1 };
      if (validPadForRem[body.length % 8] !== pad.length) {
        return { valid: false, normalized: '', formatted: '', byteLength: 0, error: 'OTP 비밀 키 형식이 올바르지 않습니다 (= 기호 위치 확인)' };
      }
    }

    if (!body || !/^[A-Z2-7]+$/.test(body)) {
      return { valid: false, normalized: '', formatted: '', byteLength: 0, error: '영문 A~Z와 숫자 2~7만 사용할 수 있습니다' };
    }

    const rem = body.length % 8;
    if (rem === 1 || rem === 3 || rem === 6) {
      return { valid: false, normalized: '', formatted: '', byteLength: 0, error: 'OTP 비밀 키 길이가 올바르지 않습니다' };
    }

    const byteLength = Math.floor((body.length * 5) / 8);
    if (byteLength < MIN_SECRET_BYTES) {
      return {
        valid: false,
        normalized: body,
        formatted: groupBase32(body),
        byteLength,
        error: '보안을 위해 26자 이상의 비밀 키가 필요합니다',
      };
    }

    return {
      valid: true,
      normalized: body,
      formatted: groupBase32(body),
      byteLength,
      error: null,
    };
  }

  /**
   * 1회용 접속 코드 모달의 단일 줄 메타 문구를 생성합니다 (개행 절대 없음).
   */
  function formatOtcMeta(ttlLabel, permLabel, customT) {
    const t = makeTranslator(customT);
    const rawTtl = ttlLabel && typeof ttlLabel === 'object' ? ttlLabel.label : ttlLabel;
    const rawPerm = permLabel && typeof permLabel === 'object' ? permLabel.label : permLabel;
    const cleanTtl = safeDisplay(rawTtl || '2시간').replace(/[\r\n\t]+/g, ' ').trim();
    const cleanPerm = safeDisplay(rawPerm || '원격 제어').replace(/[\r\n\t]+/g, ' ').trim();
    const suffix = safeDisplay(t('1회 사용 즉시 폐기 (재조회 불가)')).replace(/[\r\n\t]+/g, ' ').trim();
    return `${cleanTtl} · ${cleanPerm} · ${suffix}`;
  }

  // 그림으로만 쓴다: 페이지에 태그로 넣지 않으므로 그 안의 무엇도 실행되지 않음
  function qrImage(svg) {
    if (typeof svg !== 'string' || !svg.startsWith('<svg ')) return null;
    try {
      return el('img', { class: 'auth-qr-img', attrs: { src: 'data:image/svg+xml;base64,' + btoa(svg), alt: 'OTP QR' } });
    } catch { return null; } // not plain ASCII, so not from the service
  }

  function openSheet({ title, cls, headExtra, body, foot, initialFocus, beforeClose, onClose, t }) {
    const tr = makeTranslator(t);
    if (typeof TD.dialog === 'function') {
      return TD.dialog({
        title,
        size: 'sm',
        class: 'auth-modal ' + (cls || ''),
        headExtra,
        body,
        foot,
        initialFocus,
        beforeClose,
        onClose,
      });
    }
    let closed = false;
    const closeX = el('button', {
      class: 'ib dlg-x',
      type: 'button',
      attrs: { 'aria-label': tr('닫기') },
      on: { click: () => api.close('close') },
    }, [icon('close')]);
    const box = el('div', {
      class: 'dlg sm auth-modal ' + (cls || ''),
      attrs: { role: 'dialog', 'aria-modal': 'true', 'aria-label': title },
    }, [
      el('div', { class: 'dlg-h' }, [el('h2', { text: title })].concat(headExtra || [], [closeX])),
      body,
      foot,
    ]);
    const back = el('div', { class: 'dlg-back' }, [box]);
    const onKey = (e) => {
      if (e.key === 'Escape') api.close('escape');
    };
    const api = {
      el: box,
      back,
      close(reason) {
        if (closed) return;
        closed = true;
        document.removeEventListener('keydown', onKey);
        if (back.isConnected) back.remove();
        if (typeof onClose === 'function') onClose(reason);
      },
    };
    back.addEventListener('mousedown', (e) => {
      if (e.target === back) api.close('backdrop');
    });
    document.addEventListener('keydown', onKey);
    document.body.append(back);
    if (initialFocus && typeof initialFocus.focus === 'function') initialFocus.focus();
    return api;
  }

  async function copyText(str) {
    try { await TD.ipc.copyText(str); return true; } catch { return false; }
  }

  function formatOtcHint(item) {
    if (item.hint) return safeDisplay(item.hint);
    if (item.prefix) return `${safeDisplay(item.prefix)}-••••`;
    if (item.code) return `${safeDisplay(String(item.code).slice(0, 5))}••••`;
    return '••••-••••';
  }

  function formatOtcRemaining(item, t) {
    if (item.rem) return safeDisplay(item.rem);
    if (Number.isFinite(item.expiresAtUnix)) {
      const mins = Math.ceil((item.expiresAtUnix * 1000 - Date.now()) / 60000);
      if (mins <= 0) return t('만료됨');
      if (mins < 60) return t('{m}분 남음', { m: mins });
      const h = Math.floor(mins / 60);
      const m = mins % 60;
      return m ? t('{h}시간 {m}분 남음', { h, m }) : t('{h}시간 남음', { h });
    }
    return '';
  }

  function formatOtcPerm(item, t) {
    if (item.perm) return safeDisplay(item.perm);
    return item.viewOnly ? t('보기 전용') : t('원격 제어');
  }

  /**
   * 설정 > 원격 수신 보안 탭에 삽입되는 무인 인증 방식 · OTP · 1회용 접속 코드 섹션을 렌더링합니다.
   */
  function renderHostAuthSection(options) {
    const opts = options || {};
    const container = opts.container || null;
    const actions = opts.actions || {};
    const t = makeTranslator(opts.t);

    function normalizeHostState(s) {
      const x = s || {};
      return {
        unattendedMode: normalizePolicy(x.unattendedMode),
        pinConfigured: Boolean(x.pinConfigured),
        totpConfigured: typeof x.totpConfigured === 'boolean' ? x.totpConfigured : null, // null: 아직 모름
        totpError: x.totpError ? safeDisplay(x.totpError) : '',
        doubt: x.doubt || '', // of the whole host: 'checking' or 'unknown'
        codes: Array.isArray(x.codes) ? x.codes.slice() : [],
        codesChecking: Boolean(x.codesChecking),
        codesError: x.codesError ? safeDisplay(x.codesError) : '',
        error: x.error ? safeDisplay(x.error) : '',
        disabled: Boolean(x.disabled),
        busy: x.busy && typeof x.busy === 'object' ? x.busy : {},
        settingsAccess: x.settingsAccess || null,
        remoteControlled: Boolean(x.remoteControlled),
      };
    }

    let st = normalizeHostState(opts.state);
    const rootEl = el('div', { class: 'auth-host-wrap' });

    function modeSubtitle() {
      if (!st.unattendedMode) return { text: t('이 앱이 모르는 인증 방식입니다 · 인증 방식을 다시 고르거나 앱을 업데이트하세요'), warn: true };
      if (st.unattendedMode === 'TotpOnly') {
        if (!st.totpConfigured) return { text: t('OTP 등록 후 무인 PIN 없이 단독으로 연결합니다'), warn: true };
        return { text: t('PIN 없이 인증 앱 6자리 OTP만으로 연결합니다'), warn: false };
      }
      if (st.unattendedMode === 'PinAndTotp') {
        if (!st.totpConfigured) return { text: t('OTP 등록 후 PIN + OTP 인증이 활성화됩니다'), warn: true };
        return { text: t('무인 PIN과 6자리 OTP를 함께 확인합니다'), warn: false };
      }
      return { text: t('무인 PIN만으로 바로 연결합니다'), warn: false };
    }
    // PIN이 꺼져 있으면 PIN을 쓰는 방식은 실제로 동작하지 않으므로 고를 수 없고 선택된 것으로 보이지도 않음
    const lacksPin = (value) => !st.pinConfigured && UNATTENDED_MODES.some((m) => m.value === value && m.requiresPin);
    function modeNote() {
      if (st.totpConfigured === null) {
        return st.totpError || st.doubt === 'unknown'
          ? { text: t('상태를 확인하지 못했습니다 · 확인될 때까지 바꿀 수 없습니다'), warn: true }
          : { text: t('확인 중'), warn: false };
      }
      return lacksPin(st.unattendedMode) ? { text: t('PIN을 쓰려면 먼저 무인 PIN을 설정하세요'), warn: true } : modeSubtitle();
    }

    let drawSeq = 0;
    function draw() {
      drawSeq += 1;
      const totpUnknown = st.totpConfigured === null; // 방식도 같은 조회로 읽으므로 함께 모름
      const cannotTell = !!st.totpError || st.doubt === 'unknown';
      const errBanner = st.error
        ? el('div', { class: 'auth-err-line', attrs: { role: 'alert' } }, [
            el('span', { text: st.error }),
          ])
        : null;

      // 3-옵션 무인 인증 방식 세그먼트: PIN만 | OTP 단독 | PIN + OTP
      const modeSeg = el('div', {
        class: 'seg auth-mode-seg',
        attrs: {
          role: 'group',
          'aria-label': t('무인 인증 방식'),
          'aria-busy': st.busy.mode ? 'true' : null,
        },
      }, UNATTENDED_MODES.map((m) => el('button', {
        type: 'button',
        disabled: st.disabled || Boolean(st.busy.mode) || lacksPin(m.value) || totpUnknown,
        data: { mode: m.value },
        attrs: { 'aria-pressed': String(st.unattendedMode === m.value && !lacksPin(m.value) && !totpUnknown) },
        text: t(m.label),
        on: {
          click: () => {
            if (st.unattendedMode === m.value) return;
            needHandler(actions, 'onModeChange');
            st.unattendedMode = m.value;
            // v1.3.1: 핸들러가 update()로 이미 다시 그렸다면 중복 draw 를 하지 않는다.
            const seqBefore = drawSeq;
            actions.onModeChange(m.value);
            if (drawSeq === seqBefore) draw();
          },
        },
      })));

      const subInfo = modeNote();
      const modeRow = el('div', { class: 'auth-kv', data: { row: 'unattendedMode' } }, [
        el('div', { class: 'auth-kv-l' }, [
          el('div', { class: 'auth-kv-t', text: t('무인 인증 방식'), attrs: { 'data-tip': subInfo.text, tabindex: '0' } }),
          subInfo.warn ? el('div', { class: 'auth-kv-sub is-warn', text: subInfo.text, attrs: { 'data-tip': subInfo.text } }) : null,
        ]),
        el('div', { class: 'auth-kv-r' }, [modeSeg]),
      ]);

      // 2차 인증 OTP (TOTP) 행
      const otpSetupBtn = el('button', {
        class: 'btn sm',
        type: 'button',
        disabled: st.disabled || Boolean(st.busy.totp) || totpUnknown,
        data: { action: 'totp-setup' },
        attrs: { 'aria-busy': st.busy.totp ? 'true' : null, 'data-tip': totpUnknown ? modeNote().text : null },
        text: st.totpConfigured ? t('QR 재등록') : t('등록'),
        on: {
          click: () => {
            actions.onOpenTotpSetup(st.totpConfigured);
          },
        },
      });
      const otpDisableBtn = st.totpConfigured
        ? el('button', {
            class: 'btn sm ghost danger',
            type: 'button',
            disabled: st.disabled || Boolean(st.busy.totp),
            data: { action: 'totp-disable' },
            text: t('해제'),
            on: {
              click: () => {
                actions.onDisableTotp();
              },
            },
          })
        : null;

      const otpTip = st.totpConfigured
        ? t('30초 6자리 코드 확인 · 외부 서버 없음')
        : t('인증 앱의 6자리 코드로 오프라인 인증 · 외부 서버 없음');
      const otpRow = el('div', { class: 'auth-kv', data: { row: 'totp' } }, [
        el('div', { class: 'auth-kv-l' }, [
          el('div', { class: 'auth-kv-t', text: t('2차 인증 OTP (TOTP)'), attrs: { 'data-tip': otpTip, tabindex: '0' } }),
        ]),
        el('div', { class: 'auth-kv-r' }, [
          totpUnknown
            ? badge(cannotTell ? t('확인할 수 없음') : t('확인 중'), cannotTell ? 'warn' : '')
            : badge(st.totpConfigured ? t('사용 중') : t('꺼짐'), st.totpConfigured ? 'ok' : ''),
          otpSetupBtn,
          otpDisableBtn,
        ].filter(Boolean)),
      ]);
      const totpErrRow = totpUnknown && st.totpError
        ? el('div', { class: 'auth-err-line', attrs: { role: 'alert' } }, [
            el('span', { text: t('2차 인증 OTP 상태를 불러오지 못했습니다'), attrs: { 'data-tip': st.totpError } }),
            el('button', {
              class: 'btn sm ghost',
              type: 'button',
              disabled: Boolean(st.busy.totpRead),
              data: { action: 'totp-retry' },
              attrs: { 'aria-busy': st.busy.totpRead ? 'true' : null },
              text: t('다시 시도'),
              on: { click: () => actions.onRetryTotp() },
            }),
          ])
        : null;

      let protectionMount = null;
      if (st.settingsAccess?.support !== 'unsupported') {
        protectionMount = el('div', { class: 'sp-controls-mount' });
        if (TD.settingsAccess) {
          TD.settingsAccess.renderProtectionControls({
            container: protectionMount,
            t,
            state: st,
            actions,
          });
        } else {
          // 설정 보호를 다루는 모듈이 없으면 그 줄이 조용히 사라지지 않게 함
          protectionMount.append(el('div', { class: 'auth-err-line', attrs: { role: 'alert' } }, [
            el('span', { text: t('설정 보호를 불러오지 못했습니다') }),
            el('button', {
              class: 'btn sm ghost',
              type: 'button',
              disabled: Boolean(st.busy.protection),
              data: { action: 'protection-retry' },
              text: t('다시 시도'),
              on: { click: () => actions.onRetryProtection() },
            }),
          ]));
        }
      }

      const authGroup = el('section', {
        class: 'set-group',
        attrs: { 'aria-label': t('무인 인증 · 2차 인증') },
      }, [
        el('h4', { class: 'set-gh', text: t('무인 인증 · 2차 인증') }),
        el('div', { class: 'set-card' }, [modeRow, otpRow, totpErrRow, protectionMount].filter(Boolean)),
      ]);

      // 1회용 접속 코드 카드
      const issueBtn = el('button', {
        class: 'btn sm primary',
        type: 'button',
        disabled: st.disabled || Boolean(st.busy.otcIssue),
        data: { action: 'otc-issue' },
        attrs: { 'aria-busy': st.busy.otcIssue ? 'true' : null },
        text: t('코드 발급'),
        on: {
          click: () => {
            actions.onOpenOtcIssue();
          },
        },
      });

      const otcTip = t('고정 PIN 없이 30분~24시간 내 1회만 접속하도록 허용합니다');
      const otcHeaderRow = el('div', { class: 'auth-kv', data: { row: 'otcIssue' } }, [
        el('div', { class: 'auth-kv-l' }, [
          el('div', { class: 'auth-kv-t', text: t('임시 접속 코드 발급'), attrs: { 'data-tip': otcTip, tabindex: '0' } }),
        ]),
        el('div', { class: 'auth-kv-r' }, [issueBtn]),
      ]);

      const otcListChildren = st.codes.map((c) => {
        const id = String(c.id);
        const revoking = Boolean(st.busy.otcRevoke && st.busy.otcRevoke === id);
        return el('div', { class: 'auth-otc-row', data: { otcId: id } }, [
          el('div', { class: 'auth-otc-meta' }, [
            el('span', { class: 'dot ok', attrs: { 'aria-hidden': 'true' } }),
            el('span', { class: 'auth-otc-id mono', text: formatOtcHint(c) }),
            el('span', { class: 'auth-pill', text: formatOtcPerm(c, t) }),
            el('span', { class: 'auth-otc-rem mono', text: formatOtcRemaining(c, t) }),
          ]),
          el('button', {
            class: 'btn sm ghost danger',
            type: 'button',
            disabled: st.disabled || revoking,
            data: { revokeOtc: id },
            attrs: { 'aria-busy': revoking ? 'true' : null },
            text: t('폐기'),
            on: {
              click: () => {
                actions.onRevokeOtc(c.id);
              },
            },
          }),
        ]);
      });
      // 읽지 못한 목록을 '없음'으로 보이면 유효한 코드를 폐기하지 않게 됨
      if (st.codesError) {
        otcListChildren.push(el('div', { class: 'auth-err-line', attrs: { role: 'alert' } }, [
          el('span', { text: t('1회용 접속 코드 목록을 불러오지 못했습니다'), attrs: { 'data-tip': st.codesError } }),
          el('button', {
            class: 'btn sm ghost',
            type: 'button',
            disabled: Boolean(st.busy.otcList),
            data: { action: 'otc-retry' },
            attrs: { 'aria-busy': st.busy.otcList ? 'true' : null },
            text: t('다시 시도'),
            on: { click: () => actions.onRetryOtc() },
          }),
        ]));
      } else if (!st.codes.length) {
        otcListChildren.push(el('div', { class: 'auth-otc-empty', text: st.codesChecking ? t('확인 중') : t('발급된 활성 1회용 코드가 없습니다') }));
      }

      const otcGroup = el('section', {
        class: 'set-group',
        attrs: { 'aria-label': t('1회용 접속 코드') },
      }, [
        el('div', { class: 'auth-gh-row' }, [
          el('h4', { class: 'set-gh', text: t('1회용 접속 코드') }),
          // v1.3.1 U-08: 좁은 폭에서 말줄임될 수 있으므로 전체 문구를 툴팁으로 제공
          el('span', {
            class: 'auth-gh-note',
            text: t('1회 사용 즉시 폐기 · 24시간 인증 유지 불가'),
            attrs: { 'data-tip': t('1회 사용 즉시 폐기 · 24시간 인증 유지 불가') },
          }),
        ]),
        el('div', { class: 'set-card' }, [
          otcHeaderRow,
          el('div', { class: 'auth-otc-list', attrs: { role: 'list', 'aria-label': t('활성 1회용 코드 목록') } }, otcListChildren),
        ]),
      ]);

      rootEl.replaceChildren(...[errBanner, authGroup, otcGroup].filter(Boolean));
    }

    draw();
    if (container && typeof container.replaceChildren === 'function') {
      container.replaceChildren(rootEl);
    }

    return {
      el: rootEl,
      getState() {
        return {
          unattendedMode: st.unattendedMode,
          pinConfigured: st.pinConfigured,
          totpConfigured: st.totpConfigured,
          codesCount: st.codes.length,
        };
      },
      update(nextState) {
        st = normalizeHostState(Object.assign({}, st, nextState || {}));
        draw();
      },
      destroy() {
        if (rootEl.isConnected) rootEl.remove();
      },
    };
  }

  /**
   * 오프라인 OTP(TOTP) 등록 모달.
   * 내부 2-탭 스위처: [새 키 생성] vs [기존 OTP 키 가져오기] + 6자리 검증 코드.
   */
  function openTotpSetupDialog(options) {
    const opts = options || {};
    const t = makeTranslator(opts.t);

    // 키는 백엔드만 만든다. 없거나 틀리면 창을 열지 않는다 (오류 글에는 키를 넣지 않음)
    const issued = validateBase32Secret(opts.secret);
    if (!issued.valid) throw new Error('OTP 키를 받지 못했습니다 · 다시 시도하세요');

    let tab = opts.initialTab === 'import' ? 'import' : 'generate';
    let generatedSecret = issued.normalized;

    const errEl = el('div', { class: 'err-msg', attrs: { 'aria-live': 'polite' } });

    const tabGenBtn = el('button', {
      type: 'button',
      data: { totpTab: 'generate' },
      attrs: { role: 'tab', 'aria-selected': String(tab === 'generate'), 'aria-pressed': String(tab === 'generate') },
      text: t('새 키 생성'),
      on: { click: () => switchTab('generate') },
    });
    const tabImpBtn = el('button', {
      type: 'button',
      data: { totpTab: 'import' },
      attrs: { role: 'tab', 'aria-selected': String(tab === 'import'), 'aria-pressed': String(tab === 'import') },
      text: t('기존 OTP 키 가져오기'),
      on: { click: () => switchTab('import') },
    });
    const tabSeg = el('div', {
      class: 'seg auth-modal-tabs',
      attrs: { role: 'tablist', 'aria-label': t('OTP 키 설정 방식') },
    }, [tabGenBtn, tabImpBtn]);

    // 탭 1: 새 키 생성 (오프라인 QR + Base32 키 + 1회 표시 경고)
    const secretPill = el('div', { class: 'auth-secret-pill mono', text: groupBase32(generatedSecret) });
    const copySecretBtn = el('button', {
      class: 'ib',
      type: 'button',
      attrs: { 'aria-label': t('Base32 키 복사'), 'data-tip': t('Base32 키 복사') },
      on: {
        click: async () => {
          const ok = await copyText(generatedSecret);
          if (typeof opts.onCopySecret === 'function') opts.onCopySecret(generatedSecret, ok);
          else if (typeof TD.toast === 'function') TD.toast(t(ok ? 'Base32 키를 복사했습니다' : '클립보드에 쓸 수 없습니다'), ok ? 'ok' : 'err');
        },
      },
    }, [icon('copy', true)]);

    // QR 그림도 백엔드가 만든다. 그림이 없거나 열리지 않으면 키를 직접 입력하게 한다
    const image = qrImage(opts.qrSvg);
    const qrTitle = el('div', { class: 'auth-qr-title', text: t(image ? '인증 앱으로 QR 스캔' : '인증 앱에 이 키를 직접 입력하세요') });
    const qrFrame = image && el('div', { class: 'auth-qr-frame' }, [image]);
    image?.addEventListener('error', () => {
      qrFrame.remove();
      qrTitle.textContent = t('인증 앱에 이 키를 직접 입력하세요');
    });
    const genPanel = el('div', { class: 'auth-qr-box', data: { panel: 'generate' } }, [
      qrFrame,
      el('div', { class: 'auth-qr-info' }, [
        qrTitle,
        el('div', { class: 'auth-qr-warn', text: t('100% 오프라인 동작 · 창을 닫으면 키를 다시 볼 수 없습니다.') }),
        el('div', { class: 'auth-secret-row' }, [secretPill, copySecretBtn]),
      ]),
    ]);

    // 탭 2: 기존 OTP 키 가져오기 (서버 없이 여러 PC에 동일 OTP 공유)
    const importStatus = el('span', { class: 'auth-field-hint mono', text: t('16바이트 이상') });
    const importInput = el('input', {
      class: 'field auth-inp auth-secret-inp mono',
      type: 'text',
      attrs: {
        autocomplete: 'off',
        spellcheck: 'false',
        placeholder: 'JBSW Y3DP EHPK 3PXP ...',
        'aria-label': t('기존 Base32 OTP 키'),
      },
      on: {
        input: () => {
          errEl.textContent = '';
          const v = importInput.value.trim();
          if (!v) {
            importStatus.className = 'auth-field-hint mono';
            importStatus.textContent = t('16바이트 이상');
            return;
          }
          const check = validateBase32Secret(v);
          importStatus.className = 'auth-field-hint mono ' + (check.valid ? 'is-ok' : 'is-err');
          importStatus.textContent = check.valid
            ? t('유효함 ({n}바이트)', { n: check.byteLength })
            : t('형식 확인 필요');
        },
      },
    });
    const importPanel = el('div', { class: 'auth-import-box', data: { panel: 'import' } }, [
      el('div', { class: 'auth-note', text: t('다른 TailnetDesk PC에서 쓰는 Base32 키를 입력하면 클라우드 없이 동일한 OTP를 공유합니다.') }),
      el('div', { class: 'auth-field-group' }, [
        el('div', { class: 'auth-field-lbl' }, [
          el('span', { text: t('Base32 비밀 키') }),
          importStatus,
        ]),
        importInput,
      ]),
    ]);

    // 공용 6자리 검증 코드 입력
    const verifyInput = el('input', {
      class: 'field auth-inp auth-otp-inp mono',
      type: 'text',
      attrs: {
        inputmode: 'numeric',
        autocomplete: 'one-time-code',
        maxlength: '7',
        placeholder: '000 000',
        'aria-label': t('인증 앱 6자리 코드'),
      },
      on: {
        input: () => {
          errEl.textContent = '';
        },
      },
    });
    const verifyGroup = el('div', { class: 'auth-field-group' }, [
      el('div', { class: 'auth-field-lbl' }, [
        el('span', { text: t('앱에 표시된 6자리 코드 확인') }),
        el('span', { class: 'auth-field-hint mono', text: t('±30초 허용') }),
      ]),
      verifyInput,
    ]);

    function syncTabUi() {
      const isGen = tab === 'generate';
      tabGenBtn.setAttribute('aria-selected', String(isGen));
      tabGenBtn.setAttribute('aria-pressed', String(isGen));
      tabImpBtn.setAttribute('aria-selected', String(!isGen));
      tabImpBtn.setAttribute('aria-pressed', String(!isGen));
      genPanel.hidden = !isGen;
      importPanel.hidden = isGen;
    }

    function switchTab(next) {
      if (next === tab) return;
      tab = next;
      errEl.textContent = '';
      syncTabUi();
      if (tab === 'import') importInput.focus();
      else verifyInput.focus();
    }

    let saving = false;
    let sheet = null;
    const submitBtn = el('button', {
      class: 'btn dlg primary',
      type: 'button',
      text: t('확인 후 활성화'),
      on: { click: () => submit() },
    });

    async function submit() {
      if (saving) return;
      errEl.textContent = '';

      let activeSecret = generatedSecret;
      if (tab === 'import') {
        const res = validateBase32Secret(importInput.value);
        if (!res.valid) {
          errEl.textContent = t(res.error);
          importInput.focus();
          return;
        }
        activeSecret = res.normalized;
      }

      const code = verifyInput.value.replace(/\s+/g, '');
      if (!/^\d{6}$/.test(code)) {
        errEl.textContent = t('6자리 숫자 코드를 입력하세요');
        verifyInput.focus();
        return;
      }

      saving = true;
      submitBtn.disabled = true;
      submitBtn.setAttribute('aria-busy', 'true');
      try {
        needHandler(opts, 'onConfirm');
        await opts.onConfirm({ mode: tab, secret: activeSecret, code });
        if (sheet) sheet.close('confirmed');
      } catch (e) {
        errEl.textContent = safeDisplay(errorText(e, t('OTP 확인에 실패했습니다')));
        verifyInput.focus();
      } finally {
        saving = false;
        if (submitBtn.isConnected) {
          submitBtn.disabled = false;
          submitBtn.removeAttribute('aria-busy');
        }
      }
    }

    const onEnter = (e) => {
      if (e.isComposing || e.keyCode === 229) return;
      if (e.key === 'Enter') submit();
    };
    importInput.addEventListener('keydown', onEnter);
    verifyInput.addEventListener('keydown', onEnter);

    syncTabUi();
    const body = el('div', { class: 'dlg-b' }, [tabSeg, genPanel, importPanel, verifyGroup, errEl]);
    const foot = el('div', { class: 'dlg-f' }, [
      el('button', {
        class: 'btn dlg ghost',
        type: 'button',
        text: t('취소'),
        on: { click: () => sheet && sheet.close('cancel') },
      }),
      submitBtn,
    ]);

    sheet = openSheet({
      title: opts.reconfigure ? t('2차 인증 OTP 재등록') : t('2차 인증 OTP 등록'),
      cls: 'auth-totp-modal',
      body,
      foot,
      initialFocus: tab === 'import' ? importInput : verifyInput,
      t,
      onClose(reason) {
        importInput.value = '';
        verifyInput.value = '';
        secretPill.textContent = '';
        generatedSecret = '';
        if (typeof opts.onClose === 'function') opts.onClose(reason);
      },
    });
    return sheet;
  }

  /**
   * 1회용 접속 코드 발급 모달.
   * 유효 시간(30분 | 2시간[기본] | 24시간) + 허용 권한(원격 제어 | 보기 전용) + 단일 줄 메타.
   * 발급 전에는 임의 프리뷰 대신 마스킹 자리표시자를 표시하고, 백엔드 발급 직후 실제 코드를
   * 모달 내부에 1회 표시·자동 복사한 뒤 모달이 닫힐 때 DOM 텍스트와 메모리에서 즉시 소거합니다.
   */
  function openOtcIssueDialog(options) {
    const opts = options || {};
    const t = makeTranslator(opts.t);

    const MASKED_CODE = '••••-••••';
    const defaultTtl = OTC_TTLS.find((x) => x.default) || OTC_TTLS[1];
    let selectedTtl = OTC_TTLS.find((x) => x.id === opts.defaultTtl || x.label === opts.defaultTtl) || defaultTtl;
    let selectedPerm = opts.defaultViewOnly ? OTC_PERMS[1] : OTC_PERMS[0];
    let issuedCode = '';
    let issued = false;
    let saving = false;
    let closed = false;
    let sheet = null;

    const codeValEl = el('div', {
      class: 'auth-big-val mono',
      data: { state: 'pending' },
      text: MASKED_CODE,
    });
    const metaEl = el('div', { class: 'auth-big-meta', text: formatOtcMeta(t(selectedTtl.label), t(selectedPerm.label), t) });
    const errEl = el('div', { class: 'err-msg', attrs: { 'aria-live': 'polite' } });

    // 창을 닫으면 코드를 다시 볼 수 없으므로 복사 실패는 코드 바로 아래에 알림
    async function copyIssued() {
      const ok = await copyText(issuedCode);
      if (!closed) errEl.textContent = ok ? '' : t('코드를 복사하지 못했습니다 · 위의 코드를 직접 선택해 복사하세요');
      return ok;
    }

    const ttlButtons = OTC_TTLS.map((item) => el('button', {
      type: 'button',
      data: { ttl: item.id },
      attrs: { 'aria-pressed': String(item.id === selectedTtl.id) },
      text: t(item.label),
      on: {
        click: () => {
          if (issued || saving) return;
          selectedTtl = item;
          syncDisplay();
        },
      },
    }));

    const permButtons = OTC_PERMS.map((item) => el('button', {
      type: 'button',
      data: { perm: item.viewOnly ? 'viewOnly' : 'control' },
      attrs: { 'aria-pressed': String(item.viewOnly === selectedPerm.viewOnly) },
      text: t(item.label),
      on: {
        click: () => {
          if (issued || saving) return;
          selectedPerm = item;
          syncDisplay();
        },
      },
    }));

    const secondaryBtn = el('button', {
      class: 'btn dlg ghost',
      type: 'button',
      data: { action: 'otc-cancel' },
      text: t('취소'),
      on: {
        click: async () => {
          if (!issued) {
            if (sheet) sheet.close('cancel');
            return;
          }
          if (!issuedCode) return;
          const ok = await copyIssued();
          if (typeof opts.onCopyCode === 'function') opts.onCopyCode(ok);
          else if (ok && typeof TD.toast === 'function') TD.toast(t('1회용 접속 코드를 복사했습니다'), 'ok', { key: 'set:otc-copy' });
        },
      },
    });

    const issueBtn = el('button', {
      class: 'btn dlg primary',
      type: 'button',
      data: { action: 'otc-submit' },
      text: t('복사 후 발급 완료'),
      on: {
        click: async () => {
          if (issued) {
            if (sheet) sheet.close('issued');
            return;
          }
          if (saving) return;
          saving = true;
          errEl.textContent = '';
          issueBtn.disabled = true;
          issueBtn.setAttribute('aria-busy', 'true');
          syncDisplay();
          try {
            const payload = {
              ttlId: selectedTtl.id,
              ttlSeconds: selectedTtl.seconds,
              ttlLabel: t(selectedTtl.label),
              viewOnly: selectedPerm.viewOnly,
              permLabel: t(selectedPerm.label),
            };
            let code = '';
            needHandler(opts, 'onIssue');
            const res = await opts.onIssue(payload);
            if (res && typeof res === 'object' && typeof res.code === 'string') {
              code = safeDisplay(res.code).trim();
            } else if (typeof res === 'string') {
              code = safeDisplay(res).trim();
            }
            if (!code) {
              throw new Error(t('코드를 발급하지 못했습니다'));
            }
            if (closed) {
              code = '';
              return;
            }
            issuedCode = code;
            issued = true;
            syncDisplay();
            if (await copyIssued() && typeof TD.toast === 'function') TD.toast(t('1회용 접속 코드를 복사하고 발급했습니다'), 'ok', { key: 'set:otc' });
            if (!closed && issueBtn.isConnected && typeof issueBtn.focus === 'function') {
              issueBtn.focus();
            }
          } catch (e) {
            if (!closed) {
              errEl.textContent = safeDisplay(errorText(e, t('코드를 발급하지 못했습니다')));
            }
          } finally {
            saving = false;
            if (!closed && issueBtn.isConnected) {
              issueBtn.disabled = false;
              issueBtn.removeAttribute('aria-busy');
              syncDisplay();
            }
          }
        },
      },
    });

    function syncDisplay() {
      for (let i = 0; i < OTC_TTLS.length; i++) {
        ttlButtons[i].setAttribute('aria-pressed', String(OTC_TTLS[i].id === selectedTtl.id));
        ttlButtons[i].disabled = issued || saving;
      }
      for (let i = 0; i < OTC_PERMS.length; i++) {
        permButtons[i].setAttribute('aria-pressed', String(OTC_PERMS[i].viewOnly === selectedPerm.viewOnly));
        permButtons[i].disabled = issued || saving;
      }
      codeValEl.dataset.state = issued ? 'issued' : 'pending';
      codeValEl.textContent = issued ? issuedCode : MASKED_CODE;
      metaEl.textContent = formatOtcMeta(t(selectedTtl.label), t(selectedPerm.label), t);
      secondaryBtn.textContent = issued ? t('코드 복사') : t('취소');
      secondaryBtn.dataset.action = issued ? 'otc-copy' : 'otc-cancel';
      secondaryBtn.disabled = saving && !issued;
      issueBtn.textContent = issued ? t('닫기') : t('복사 후 발급 완료');
      issueBtn.dataset.action = issued ? 'otc-done' : 'otc-submit';
    }

    const body = el('div', { class: 'dlg-b' }, [
      el('div', { class: 'auth-opt-row' }, [
        el('span', { class: 'auth-opt-lbl', text: t('유효 시간') }),
        el('div', { class: 'seg auth-opt-seg', attrs: { role: 'group', 'aria-label': t('유효 시간') } }, ttlButtons),
      ]),
      el('div', { class: 'auth-opt-row' }, [
        el('span', { class: 'auth-opt-lbl', text: t('허용 권한') }),
        el('div', { class: 'seg auth-opt-seg', attrs: { role: 'group', 'aria-label': t('허용 권한') } }, permButtons),
      ]),
      el('div', { class: 'auth-big-code' }, [codeValEl, metaEl]),
      errEl,
    ]);

    const foot = el('div', { class: 'dlg-f' }, [secondaryBtn, issueBtn]);

    sheet = openSheet({
      title: t('1회용 접속 코드 발급'),
      cls: 'auth-otc-modal',
      body,
      foot,
      initialFocus: issueBtn,
      t,
      // 발급 요청 뒤에는 코드가 만들어지므로, 결과를 보여 주기 전에는 닫지 않음
      // 설정 접근이 막혔을 때는 예외: 늦게 온 코드는 보여 주지 않고 버림
      beforeClose: (reason) => reason === 'revoked' || !saving || issued,
      onClose(reason) {
        closed = true;
        issued = false;
        issuedCode = '';
        codeValEl.textContent = '';
        codeValEl.dataset.state = 'closed';
        errEl.textContent = '';
        if (typeof opts.onClose === 'function') opts.onClose(reason);
      },
    });
    return sheet;
  }

  /**
   * 클라이언트 원격 연결 인증 다이얼로그.
   * 호스트 정책(PinOnly | TotpOnly | PinAndTotp)과 EXT_AUTH_TOTP_OTC 지원 여부에 따라 자동 적응합니다.
   * '24시간 인증 유지' 체크박스는 PIN/OTP 탭에서만 표시되며 1회용 코드 탭에서는 숨김 + 비활성화됩니다.
   */
  function openClientAuthDialog(options) {
    const opts = options || {};
    const t = makeTranslator(opts.t);

    // 상대 PC의 방식을 모르면 둘 다 물음
    const policy = normalizePolicy(opts.policy) || 'PinAndTotp';
    const modeMeta = UNATTENDED_MODES.find((m) => m.value === policy);
    const hasExtFlag = opts.supportsTotpOtc ?? policy !== 'PinOnly';
    const allowRemember = opts.allowRemember !== false;
    const allowApprovalPopup = opts.allowApprovalPopup !== false;

    let tab = hasExtFlag && opts.initialTab === 'otc' ? 'otc' : 'unattended';
    let savedRemember = Boolean(opts.defaultRemember) && allowRemember;

    const peerName = safeDisplay(opts.peerName || '');
    const peerIp = safeDisplay(opts.peerIp || '');
    const peerLine = [peerName, peerIp, opts.path].filter(Boolean).join(' · ');

    const errEl = el('div', {
      class: 'auth-err-line',
      hidden: !opts.error,
      attrs: { role: 'alert' },
    }, [el('span', { text: opts.error ? safeDisplay(opts.error) : '' })]);

    function setError(msg) {
      const clean = safeDisplay(msg || '');
      errEl.hidden = !clean;
      errEl.firstElementChild.textContent = clean;
    }

    const unattendedTabLabel = policy === 'PinAndTotp'
      ? t('무인 PIN + OTP')
      : policy === 'TotpOnly'
        ? t('OTP 인증')
        : t('무인 PIN');

    const tabUnattendedBtn = el('button', {
      type: 'button',
      data: { cmode: 'unattended' },
      attrs: { role: 'tab', 'aria-selected': String(tab === 'unattended'), 'aria-pressed': String(tab === 'unattended') },
      text: unattendedTabLabel,
      on: { click: () => switchTab('unattended') },
    });
    const tabOtcBtn = el('button', {
      type: 'button',
      data: { cmode: 'otc' },
      attrs: { role: 'tab', 'aria-selected': String(tab === 'otc'), 'aria-pressed': String(tab === 'otc') },
      text: t('1회용 접속 코드'),
      on: { click: () => switchTab('otc') },
    });
    const modeSwitcher = hasExtFlag
      ? el('div', {
          class: 'seg auth-modal-tabs auth-client-tabs',
          attrs: { role: 'tablist', 'aria-label': t('인증 방식 선택') },
        }, [tabUnattendedBtn, tabOtcBtn])
      : null;

    // PIN 입력 (PinOnly, PinAndTotp)
    const pinInput = modeMeta.requiresPin
      ? el('input', {
          class: 'field auth-inp mono',
          type: 'password',
          attrs: {
            inputmode: 'numeric',
            autocomplete: 'off',
            maxlength: '12',
            placeholder: t('무인 PIN 입력'),
            'aria-label': t('무인 PIN'),
          },
          on: { input: () => setError('') },
        })
      : null;

    const pinGroup = pinInput
      ? el('div', { class: 'auth-field-group' }, [
          el('div', { class: 'auth-field-lbl' }, [
            el('span', { text: t('무인 PIN') }),
            el('span', { class: 'auth-field-hint mono', text: t('6~12자리') }),
          ]),
          pinInput,
        ])
      : null;

    // The PIN was typed a moment ago and not sent. The caller keeps it; this window only knows that it is there.
    const kept = pinGroup && opts.keptPin && opts.keptPin.held() ? opts.keptPin : null;
    if (kept) setError(''); // nothing went wrong: the PC only wants the OTP as well
    const keptNote = kept ? el('div', { class: 'auth-note', data: { role: 'pin-kept-note' }, text: safeDisplay(opts.keptNote || '') }) : null;
    const keptRow = kept
      ? el('div', { class: 'auth-pin-kept' }, [
          el('span', { class: 'auth-note', text: t('무인 PIN은 이미 입력했습니다') }),
          el('button', {
            class: 'btn ghost sm',
            type: 'button',
            text: t('PIN 다시 입력'),
            on: { click: () => { forgetPin(); setError(''); pinInput.focus(); } },
          }),
        ])
      : null;
    if (pinGroup) pinGroup.hidden = !!kept;
    function showPinInput() {
      keptNote.hidden = keptRow.hidden = true;
      pinGroup.hidden = false;
    }
    function forgetPin() {
      if (!kept) return;
      kept.onDrop(null);
      kept.drop();
      showPinInput();
    }
    // Dropped from outside, by the time limit or a lock of the PC.
    if (kept) kept.onDrop(() => {
      const move = keptRow.contains(document.activeElement); // its button goes away
      showPinInput();
      setError(t('PIN을 지웠습니다 · 다시 입력하세요'));
      if (move) pinInput.focus();
    });

    // OTP 입력 (TotpOnly, PinAndTotp)
    const otpInput = modeMeta.requiresTotp
      ? el('input', {
          class: 'field auth-inp auth-otp-inp mono',
          type: 'text',
          attrs: {
            inputmode: 'numeric',
            autocomplete: 'one-time-code',
            maxlength: '7',
            placeholder: '000 000',
            'aria-label': t('2차 인증 OTP (6자리)'),
          },
          on: { input: () => setError('') },
        })
      : null;

    const otpGroup = otpInput
      ? el('div', { class: 'auth-field-group' }, [
          el('div', { class: 'auth-field-lbl' }, [
            el('span', { text: t('2차 인증 OTP (6자리)') }),
            el('span', { class: 'auth-field-hint mono', text: 'Google Auth · Bitwarden' }),
          ]),
          otpInput,
        ])
      : null;

    // 24시간 인증 유지 체크박스 — PIN/OTP 탭 전용 (1회용 코드 탭에서는 hidden + disabled!)
    const rememberInput = el('input', {
      type: 'checkbox',
      attrs: { autocomplete: 'off' },
      on: {
        change: () => {
          if (tab !== 'otc') savedRemember = rememberInput.checked;
        },
      },
    });
    rememberInput.checked = savedRemember;
    const rememberText = policy === 'PinAndTotp'
      ? t('24시간 인증 유지 (다시 연결할 때 PIN·OTP 생략)')
      : policy === 'TotpOnly'
        ? t('24시간 인증 유지 (다시 연결할 때 OTP 생략)')
        : t('24시간 인증 유지 (다시 연결할 때 PIN 생략)');
    const rememberLabel = el('label', { class: 'auth-chk', data: { role: 'remember-device' } }, [
      rememberInput,
      el('span', { class: 'ell', text: rememberText }),
    ]);

    // Nobody can say yet which sign-in the PC wants, and it may have no PIN at all.
    const otpOnlyBtn = opts.onOtpOnly && policy === 'PinAndTotp' ? el('button', {
      class: 'btn ghost sm auth-otp-only',
      type: 'button',
      text: t('PIN 없이 OTP만 입력'),
      on: {
        click: () => {
          const remember = rememberInput.checked;
          sheet.close('otp-only');
          opts.onOtpOnly({ remember });
        },
      },
    }) : null;
    const unattendedPanel = el('div', {
      class: 'auth-tab-panel',
      data: { authPanel: 'unattended' },
    }, [keptNote, keptRow, pinGroup, otpGroup, otpOnlyBtn, allowRemember ? rememberLabel : null].filter(Boolean));

    // 1회용 접속 코드 입력 (EXT_AUTH_TOTP_OTC 지원 시)
    const otcInput = el('input', {
      class: 'field auth-inp auth-code-inp mono',
      type: 'text',
      attrs: {
        autocomplete: 'off',
        spellcheck: 'false',
        maxlength: '9',
        placeholder: 'XXXX-XXXX',
        'aria-label': t('1회용 접속 코드 (8자리)'),
      },
      on: { input: () => setError('') },
    });
    const otcPanel = el('div', {
      class: 'auth-tab-panel',
      data: { authPanel: 'otc' },
    }, [
      el('div', { class: 'auth-field-group' }, [
        el('div', { class: 'auth-field-lbl' }, [
          el('span', { text: t('1회용 접속 코드 (8자리)') }),
          el('span', { class: 'auth-field-hint mono', text: t('대소문자 무관') }),
        ]),
        otcInput,
      ]),
      el('div', {
        class: 'auth-note',
        text: t('연결되면 이 코드는 더 쓸 수 없습니다. 24시간 인증 유지는 쓸 수 없습니다.'),
      }),
    ]);

    function syncTabUi() {
      const isOtc = hasExtFlag && tab === 'otc';
      tabUnattendedBtn.setAttribute('aria-selected', String(!isOtc));
      tabUnattendedBtn.setAttribute('aria-pressed', String(!isOtc));
      tabOtcBtn.setAttribute('aria-selected', String(isOtc));
      tabOtcBtn.setAttribute('aria-pressed', String(isOtc));

      unattendedPanel.hidden = isOtc;
      otcPanel.hidden = !isOtc;

      // 1회용 코드 탭에서는 24시간 인증 유지 체크박스를 반드시 숨기고 비활성화 + 체크 해제
      if (isOtc || !allowRemember) {
        rememberLabel.hidden = true;
        rememberInput.disabled = true;
        rememberInput.checked = false;
      } else {
        rememberLabel.hidden = false;
        rememberInput.disabled = false;
        rememberInput.checked = savedRemember;
      }
    }

    function switchTab(next) {
      if (!hasExtFlag || next === tab) return;
      tab = next;
      forgetPin();
      for (const input of [pinInput, otpInput, otcInput]) if (input) input.value = '';
      setError('');
      syncTabUi();
      if (tab === 'otc') otcInput.focus();
      else (pinInput || otpInput)?.focus();
    }

    let submitting = false;
    let sheet = null;
    const connectBtn = el('button', {
      class: 'btn dlg primary',
      type: 'button',
      text: t('연결'),
      on: { click: () => submit() },
    });

    async function submit() {
      if (submitting) return;
      setError('');

      let payload = null;
      if (hasExtFlag && tab === 'otc') {
        const cleanOtc = otcInput.value.replace(/[\s-]+/g, '').toUpperCase();
        if (!/^[A-Z0-9]{8}$/.test(cleanOtc)) {
          setError(t('8자리 1회용 접속 코드를 입력하세요'));
          otcInput.focus();
          return;
        }
        payload = {
          authKind: 'otc',
          policy,
          pin: null,
          otp: null,
          otc: `${cleanOtc.slice(0, 4)}-${cleanOtc.slice(4)}`,
          remember: false,
        };
      } else {
        let pin = null;
        let otp = null;
        const usesKept = !!kept && pinGroup.hidden;
        if (modeMeta.requiresPin && !usesKept) {
          pin = (pinInput ? pinInput.value : '').trim();
          if (!/^\d{6,12}$/.test(pin)) {
            setError(t('무인 PIN은 숫자 6~12자리입니다'));
            if (pinInput) pinInput.focus();
            return;
          }
        }
        if (modeMeta.requiresTotp) {
          otp = (otpInput ? otpInput.value : '').replace(/\s+/g, '');
          if (!/^\d{6}$/.test(otp)) {
            setError(t('6자리 OTP 코드를 입력하세요'));
            if (otpInput) otpInput.focus();
            return;
          }
        }
        if (usesKept) {
          pin = kept.take();
          showPinInput();
          if (!pin) {
            setError(t('PIN을 지웠습니다 · 다시 입력하세요'));
            pinInput.focus();
            return;
          }
        }
        const authKind = policy === 'PinAndTotp' ? 'pinAndTotp' : policy === 'TotpOnly' ? 'totp' : 'pin';
        payload = {
          authKind,
          policy,
          pin,
          otp,
          otc: null,
          remember: allowRemember && !rememberInput.disabled && rememberInput.checked,
        };
      }

      submitting = true;
      connectBtn.disabled = true;
      connectBtn.setAttribute('aria-busy', 'true');
      try {
        needHandler(opts, 'onSubmit');
        await opts.onSubmit(payload);
        if (sheet) sheet.close('submit');
      } catch (e) {
        setError(errorText(e, t('인증에 실패했습니다')));
      } finally {
        submitting = false;
        if (connectBtn.isConnected) {
          connectBtn.disabled = false;
          connectBtn.removeAttribute('aria-busy');
        }
      }
    }

    const onEnter = (e) => {
      if (e.isComposing || e.keyCode === 229) return;
      if (e.key === 'Enter') submit();
    };
    if (pinInput) pinInput.addEventListener('keydown', onEnter);
    if (otpInput) otpInput.addEventListener('keydown', onEnter);
    otcInput.addEventListener('keydown', onEnter);

    syncTabUi();

    const hostBar = peerLine
      ? el('div', { class: 'auth-host-bar' }, [
          el('div', { class: 'auth-host-peer mono' }, [
            el('span', { class: 'dot ' + (opts.relayed ? 'vio' : 'ok'), attrs: { 'aria-hidden': 'true' } }),
            el('span', { class: 'ell', text: peerLine }),
          ]),
          opts.viewOnly ? badge(t('보기 전용'), '') : null,
        ].filter(Boolean))
      : null;

    const body = el('div', { class: 'dlg-b' }, [
      hostBar,
      modeSwitcher,
      errEl,
      unattendedPanel,
      hasExtFlag ? otcPanel : null,
      opts.layoutRow || null,
    ].filter(Boolean));

    const footItems = [];
    if (allowApprovalPopup) {
      footItems.push(el('button', {
        class: 'btn ghost sm',
        type: 'button',
        text: t('승인 팝업으로 요청'),
        on: {
          click: () => {
            forgetPin(); // first, or the new attempt drops it and the window says so
            // The choice counts here on the other tab too: only a one-time code cannot be remembered.
            opts.onRequestApproval({ remember: savedRemember });
            if (sheet) sheet.close('approval');
          },
        },
      }));
    }
    footItems.push(el('button', { class: 'btn dlg ghost', type: 'button', text: t('취소'), on: { click: () => sheet && sheet.close('cancel') } }), connectBtn);

    const foot = el('div', {
      class: 'dlg-f' + (allowApprovalPopup ? ' auth-client-foot' : ''),
    }, footItems);

    const initialFocus = tab === 'otc' ? otcInput : ((!kept && pinInput) || otpInput || connectBtn);

    sheet = openSheet({
      title: t('원격 연결 인증'),
      cls: 'auth-client-modal',
      headExtra: [badge('TLS 1.3', 'ok')],
      body,
      foot,
      initialFocus,
      t,
      onClose(reason) {
        if (pinInput) pinInput.value = '';
        if (otpInput) otpInput.value = '';
        otcInput.value = '';
        forgetPin();
        if (reason !== 'submit' && reason !== 'approval' && typeof opts.onCancel === 'function') {
          opts.onCancel(reason);
        }
        if (typeof opts.onClose === 'function') opts.onClose(reason);
      },
    });
    return sheet;
  }

  const api = {
    UNATTENDED_MODES,
    OTC_TTLS,
    validateBase32Secret,
    formatOtcMeta,
    renderHostAuthSection,
    openTotpSetupDialog,
    openOtcIssueDialog,
    openClientAuthDialog,
  };

  TD.authModals = api;

  if (typeof module !== 'undefined' && module.exports) {
    module.exports = api;
  }
})();

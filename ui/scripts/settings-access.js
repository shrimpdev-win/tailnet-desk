/* TailnetDesk v1.3.x — 설정 접근 보호 UI (설정 잠금 · 원격 연결 중 설정 변경 · 잠금 해제 · 관리자 복구)
 * HTML 문자열 주입 0건 · 인라인 style 0건 · 이모지 0건 · CSP 'self' 완전 준수. */
(function () {
  'use strict';

  const root = typeof window !== 'undefined' ? window : globalThis;
  const TD = (root.TD = root.TD || {});

  const REMOTE_OPTIONS = Object.freeze([
    Object.freeze({ value: 'allowAll', label: '모든 PC', requiresTotp: false }),
    Object.freeze({ value: 'trustedOnly', label: '신뢰한 PC만', requiresTotp: false }),
    Object.freeze({ value: 'trustedWithOtp', label: '신뢰한 PC + OTP', requiresTotp: true }),
    Object.freeze({ value: 'pausedOrLocalOnly', label: '허용 안 함', requiresTotp: false }),
  ]);

  const LOCAL_MODES = Object.freeze([
    Object.freeze({ value: 'pinOnly', label: 'PIN', requiresPin: true, requiresTotp: false }),
    Object.freeze({ value: 'totpOnly', label: 'OTP', requiresPin: false, requiresTotp: true }),
    Object.freeze({ value: 'pinAndTotp', label: 'PIN + OTP', requiresPin: true, requiresTotp: true }),
  ]);

  function makeTranslator(customT) {
    if (typeof customT === 'function') return customT;
    if (typeof TD.t === 'function') return TD.t;
    return function fallbackT(src, vars) {
      const s = String(src == null ? '' : src);
      if (!vars) return s;
      return s.replace(/\{(\w+)\}/g, (m, k) => (vars[k] == null ? '' : String(vars[k])));
    };
  }

  function el(tag, props, children) {
    const node = document.createElement(tag);
    if (props) {
      for (const [k, v] of Object.entries(props)) {
        if (v == null || v === false) continue;
        if (k === 'class') node.className = v;
        else if (k === 'text') node.textContent = String(v);
        else if (k === 'id') node.id = v;
        else if (k === 'type') node.type = v;
        else if (k === 'value') node.value = String(v);
        else if (k === 'disabled') node.disabled = Boolean(v);
        else if (k === 'checked') node.checked = Boolean(v);
        else if (k === 'hidden') node.hidden = Boolean(v);
        else if (k === 'placeholder') node.placeholder = String(v);
        else if (k === 'maxLength') node.maxLength = v;
        else if (k === 'autocomplete') node.autocomplete = v;
        else if (k === 'inputMode') node.inputMode = v;
        else if (k === 'data') {
          for (const [dk, dv] of Object.entries(v)) {
            if (dv != null) node.dataset[dk] = String(dv);
          }
        } else if (k === 'attrs') {
          for (const [ak, av] of Object.entries(v)) {
            if (av != null && av !== false) node.setAttribute(ak, av === true ? '' : String(av));
          }
        } else if (k === 'on') {
          for (const [ev, fn] of Object.entries(v)) {
            if (typeof fn === 'function') node.addEventListener(ev, fn);
          }
        }
      }
    }
    if (Array.isArray(children)) {
      for (const c of children) {
        if (c == null || c === false) continue;
        node.appendChild(typeof c === 'string' ? document.createTextNode(c) : c);
      }
    }
    return node;
  }

  function nowMs() {
    if (typeof performance !== 'undefined' && typeof performance.now === 'function') {
      return performance.now();
    }
    return Date.now();
  }

  let clockAnchor = { hostUnix: 0, atMs: 0 };

  function recordHostClock(hostUnix) {
    if (!Number.isFinite(hostUnix) || hostUnix <= 0) return;
    if (hostUnix !== clockAnchor.hostUnix || clockAnchor.atMs === 0) {
      clockAnchor = { hostUnix, atMs: nowMs() };
    }
  }

  function currentHostUnix(fallbackHostUnix) {
    const baseUnix = Number.isFinite(fallbackHostUnix) && fallbackHostUnix > 0
      ? fallbackHostUnix
      : clockAnchor.hostUnix;
    if (!baseUnix || !Number.isFinite(baseUnix)) return 0;
    if (clockAnchor.hostUnix === baseUnix && clockAnchor.atMs > 0) {
      const elapsedSec = Math.max(0, Math.floor((nowMs() - clockAnchor.atMs) / 1000));
      return baseUnix + elapsedSec;
    }
    return baseUnix;
  }

  function formatHostClock(hostUnix) {
    if (!hostUnix || !Number.isFinite(hostUnix)) return '';
    try {
      const d = new Date(hostUnix * 1000);
      const hh = String(d.getHours()).padStart(2, '0');
      const mm = String(d.getMinutes()).padStart(2, '0');
      const ss = String(d.getSeconds()).padStart(2, '0');
      return `${hh}:${mm}:${ss}`;
    } catch (_) {
      return '';
    }
  }

  function localFactors(mode) {
    if (mode === 'pinOnly') return { pin: true, totp: false };
    if (mode === 'totpOnly') return { pin: false, totp: true };
    if (mode === 'pinAndTotp') return { pin: true, totp: true };
    return { pin: false, totp: false };
  }

  /* Who asks for the PIN or OTP now: the settings lock, or only the choice for remote connections? Every window that asks
   * takes its words from here. The gate names what is still missing, so a lock that is open already does not count.
   * Without a remote connection it can only be the lock. A lock that is not known counts as one. */
  function lockAsks(access) {
    const gate = access?.gate, local = access?.policy?.local;
    if (gate?.state !== 'authenticationRequired') return false;
    if (!gate.remoteSession) return true;
    if (local === 'off') return false;
    const f = localFactors(local);
    return f.pin || f.totp ? !!((gate.pin && f.pin) || (gate.totp && f.totp)) : true;
  }

  function isLocalStrengthening(prevMode, nextMode) {
    const a = localFactors(prevMode);
    const b = localFactors(nextMode);
    return (!a.pin && b.pin) || (!a.totp && b.totp);
  }

  /* 빠졌거나 모르는 값이 하나라도 있으면 알 수 없는 상태. 꺼짐이나 모두 허용으로 채우지 않음 */
  function knownPolicy(access) {
    const p = access && access.policy;
    if (!p || !Number.isSafeInteger(p.revision) || p.revision < 0) return null;
    if (!REMOTE_OPTIONS.some((o) => o.value === p.remote)) return null;
    return p.local === 'off' || LOCAL_MODES.some((m) => m.value === p.local) ? p : null;
  }

  function pickDefaultLocalMode(pinConfigured, totpConfigured) {
    if (pinConfigured && totpConfigured) return 'pinAndTotp';
    if (totpConfigured) return 'totpOnly';
    if (pinConfigured) return 'pinOnly';
    return 'off';
  }

  function remoteHintText(remote, t) {
    if (remote === 'trustedOnly') return t('기기 관리에서 신뢰로 표시한 PC만 설정을 열 수 있습니다 · 1회용 코드나 보기 전용 연결에서는 열 수 없습니다');
    if (remote === 'trustedWithOtp') return t('신뢰로 표시한 PC에서 연결마다 OTP를 한 번 확인하면 열 수 있습니다 · 1회용 코드나 보기 전용 연결에서는 열 수 없습니다');
    if (remote === 'pausedOrLocalOnly') return t('원격 연결 중에는 설정을 열 수 없습니다 · 화면 공유를 일시 중지하거나 연결을 끊은 뒤 바꾸세요');
    return t('원격 연결 중에도 설정창을 열고 변경할 수 있습니다');
  }

  /**
   * Renders the two protection rows inside the `무인 인증 · 2차 인증` card
   * directly below the `2차 인증 OTP (TOTP)` row.
   */
  function renderProtectionControls({ container, t: customT, state, actions }) {
    if (!container) return;
    const t = makeTranslator(customT);
    const access = state.settingsAccess || null;
    if (access && access.hostUnix) recordHostClock(access.hostUnix);
    if (access && access.support === 'unsupported') {
      container.replaceChildren();
      return;
    }

    const policy = knownPolicy(access);
    if (!policy && state.doubt) { // the service was not read yet: nothing to press here changes that
      container.replaceChildren(el('div', { class: 'auth-kv sp-divider', data: { row: 'settings-protection-unknown' } }, [
        el('div', { class: 'auth-kv-l' }, [el('div', { class: 'auth-kv-t', text: t('설정 보호') })]),
        el('div', { class: 'auth-kv-r' }, [TD.badge(state.doubt === 'unknown' ? t('확인할 수 없음') : t('확인 중'), state.doubt === 'unknown' ? 'warn' : '')]),
      ]));
      return;
    }
    if (!policy) {
      container.replaceChildren(el('div', { class: 'auth-kv sp-divider', data: { row: 'settings-protection-unknown' } }, [
        el('div', { class: 'auth-kv-l' }, [
          el('div', { class: 'auth-kv-t', text: t('설정 보호') }),
          el('div', { class: 'sp-note', attrs: { role: 'alert' }, text: t('상태를 확인하지 못했습니다 · 확인될 때까지 바꿀 수 없습니다') }),
        ]),
        el('div', { class: 'auth-kv-r' }, [
          el('button', {
            type: 'button',
            class: 'btn sm',
            text: t('다시 시도'),
            disabled: Boolean(state.busy && state.busy.protection),
            data: { action: 'protection-retry' },
            on: { click: () => actions.onRetryProtection() },
          }),
        ]),
      ]));
      return;
    }
    const { remote, local } = policy;
    const localOn = local !== 'off';
    const pinOk = Boolean(state.pinConfigured);
    const totpOk = Boolean(state.totpConfigured);
    const totpUnknown = state.totpConfigured === null; // 모르는 동안에는 OTP 없이 켜지지 않게 함
    const unknownText = () => t('OTP 등록 상태를 확인할 수 없어 지금은 바꿀 수 없습니다');
    const totpTip = () => (totpUnknown ? unknownText() : t('먼저 2차 인증 OTP를 등록하세요'));
    const localSupported = Boolean(access.localAuthSupported);
    const busy = Boolean(state.busy && state.busy.protection);
    const disabledAll = Boolean(state.disabled) || busy;

    const rows = [];

    // 1. Local settings change authentication (Opt-in, default OFF, service-only)
    const canEnableAnyLocal = localSupported && (pinOk || totpOk);
    // 서비스는 원격 조작 중의 PIN/OTP 확인을 로컬 인증 강화의 증명으로 받지 않으므로, 물어보기 전에 막음
    const remoteControlled = Boolean(state.remoteControlled);
    const toggleDisabled = disabledAll || (!localOn && (!canEnableAnyLocal || remoteControlled || totpUnknown));
    const localSub = !localSupported
      ? t('Windows 서비스 설치 시 사용 가능')
      : localOn
        ? t('원격 연결 중에도 묻습니다')
        : totpUnknown
        ? unknownText()
        : (!pinOk && !totpOk)
          ? t('먼저 무인 PIN 또는 2차 인증 OTP를 설정하세요')
          : remoteControlled
            ? t('원격 연결 중에는 켤 수 없습니다 · 이 PC에서 직접 켜세요')
            : '';

    const localSwitch = el('button', {
      type: 'button',
      class: 'switch',
      disabled: toggleDisabled,
      attrs: {
        role: 'switch',
        'aria-checked': localOn ? 'true' : 'false',
        'aria-label': t('설정 잠금'),
        'aria-busy': busy ? 'true' : null,
      },
      on: {
        click: () => {
          if (toggleDisabled) return;
          const nextLocal = localOn ? 'off' : pickDefaultLocalMode(pinOk, totpOk);
          if (nextLocal === local) return;
          if (actions && typeof actions.onChangeProtection === 'function') {
            actions.onChangeProtection({
              expectedRevision: policy.revision,
              remote,
              local: nextLocal,
              strengthensLocal: isLocalStrengthening(local, nextLocal),
              turnsOn: true,
              fromService: localSupported,
            });
          }
        },
      },
    }, [el('span', { class: 'trk', attrs: { 'aria-hidden': 'true' } })]);

    const localTopRow = el('div', { class: 'auth-kv sp-divider', data: { row: 'local-settings-auth' } }, [
      el('div', { class: 'auth-kv-l' }, [
        el('div', {
          class: 'auth-kv-t',
          text: t('설정 잠금'),
          attrs: {
            'data-tip': t('이 PC를 쓸 수 있는 다른 사람이 설정을 바꾸지 못하게 합니다 · 켜거나 복구할 때 관리자 권한(UAC)이 필요합니다'),
            tabindex: '0',
          },
        }),
        el('div', { class: 'sp-note', text: t('이 PC의 설정을 열거나 바꿀 때 PIN이나 OTP를 묻습니다') }),
        localSub && el('div', { class: 'sp-note', text: localSub }),
      ]),
      el('div', { class: 'auth-kv-r' }, [localSwitch]),
    ]);
    rows.push(localTopRow);

    if (localOn && localSupported) {
      const modeSeg = el('div', {
        class: 'seg auth-mode-seg sp-local-modes',
        attrs: { role: 'group', 'aria-label': t('잠금 해제 방법') },
      }, LOCAL_MODES.map((m) => {
        const active = local === m.value;
        const missingPin = m.requiresPin && !pinOk;
        const missingTotp = m.requiresTotp && !totpOk;
        const remoteBlocked = remoteControlled && isLocalStrengthening(local, m.value);
        const mDisabled = disabledAll || missingPin || missingTotp || remoteBlocked;
        const tip = missingPin
          ? t('먼저 무인 PIN을 설정하세요')
          : missingTotp
            ? totpTip()
            : remoteBlocked
              ? t('원격 연결 중에는 켤 수 없습니다 · 이 PC에서 직접 켜세요')
              : null;
        return el('button', {
          type: 'button',
          text: t(m.label),
          disabled: mDisabled,
          data: { localAuthMode: m.value },
          attrs: {
            'aria-pressed': active ? 'true' : 'false',
            'data-tip': tip,
          },
          on: {
            click: () => {
              if (mDisabled || active) return;
              if (actions && typeof actions.onChangeProtection === 'function') {
                actions.onChangeProtection({
                  expectedRevision: policy.revision,
                  remote,
                  local: m.value,
                  strengthensLocal: isLocalStrengthening(local, m.value),
                  fromService: localSupported,
                });
              }
            },
          },
        });
      }));
      rows.push(el('div', { class: 'auth-kv sp-subrow', data: { row: 'local-settings-auth-mode' } }, [
        el('div', { class: 'auth-kv-l' }, [
          el('div', { class: 'sp-note', text: t('잠금 해제 방법') }),
        ]),
        el('div', { class: 'auth-kv-r' }, [modeSeg]),
      ]));
    }

    // 2. Remote settings access policy (default AllowAll)
    const remoteSeg = el('div', {
      class: 'seg auth-mode-seg sp-remote-seg',
      attrs: { role: 'group', 'aria-label': t('원격 연결 중 설정 변경') },
    }, REMOTE_OPTIONS.map((opt) => {
      const active = remote === opt.value;
      const missingTotp = opt.requiresTotp && !totpOk;
      const oDisabled = disabledAll || missingTotp;
      return el('button', {
        type: 'button',
        text: t(opt.label),
        disabled: oDisabled,
        data: { remoteSettingsAccess: opt.value },
        attrs: {
          'aria-pressed': active ? 'true' : 'false',
          'data-tip': missingTotp ? totpTip() : null,
        },
        on: {
          click: () => {
            if (oDisabled || active) return;
            if (actions && typeof actions.onChangeProtection === 'function') {
              actions.onChangeProtection({
                expectedRevision: policy.revision,
                remote: opt.value,
                local,
                strengthensLocal: false,
                fromService: localSupported,
              });
            }
          },
        },
      });
    }));

    const remoteRow = el('div', { class: 'auth-kv sp-divider', data: { row: 'remote-settings-access' } }, [
      el('div', { class: 'auth-kv-l' }, [
        el('div', {
          class: 'auth-kv-t',
          text: t('원격 연결 중 설정 변경'),
        }),
        el('div', { class: 'sp-note', text: t('원격으로 연결한 동안 이 PC의 설정을 바꿀 수 있는 PC를 정합니다') }),
        el('div', { class: 'sp-note', text: remoteHintText(remote, t) }),
      ]),
      el('div', { class: 'auth-kv-r' }, [remoteSeg]),
    ]);
    rows.push(remoteRow);

    container.replaceChildren(...rows);
  }

  /**
   * Opens a clean modal for PIN/OTP verification — used both for unlocking
   * gated Settings and for proving live credentials before enabling LocalSettingsAuth.
   */
  function openVerifyDialog({
    title,
    reason,
    result,
    requirePin,
    requireTotp,
    remoteSession,
    hostUnix,
    fetchHostUnix,
    allowRecovery,
    recovery = RECOVERY_TEXT.service,
    confirmLabel,
    t: customT,
    onSubmit,
    onRecover,
    onClose,
  }) {
    const t = makeTranslator(customT);
    if (hostUnix) recordHostClock(hostUnix);
    const openedAnchor = Number.isFinite(hostUnix) && hostUnix > 0
      ? (clockAnchor.hostUnix === hostUnix
          ? { hostUnix: clockAnchor.hostUnix, atMs: clockAnchor.atMs }
          : { hostUnix, atMs: nowMs() })
      : null;
    const errEl = el('div', { class: 'err-msg', attrs: { role: 'alert', 'aria-live': 'polite' }, hidden: true });
    const clockEl = el('div', { class: 'sp-clock-hint', hidden: true });

    let pinInput = null;
    let otpInput = null;
    const fields = [];

    // Why it is asked, what to enter and what happens then. Only what is really asked for is named, as something that exists already.
    const what = t(requirePin && requireTotp ? '등록해 둔 무인 PIN과 OTP를' : requireTotp ? '등록해 둔 OTP를' : '등록해 둔 무인 PIN을');
    fields.push(el('p', { class: 'sp-gate-msg', text: reason + '\n' + t(result, { what }) }));
    if (requirePin) {
      pinInput = el('input', {
        type: 'password',
        class: 'field auth-inp mono',
        id: 'sp-pin-input',
        placeholder: t('무인 PIN 입력'),
        autocomplete: 'off',
        inputMode: 'numeric',
        maxLength: 64,
      });
      fields.push(el('label', { class: 'auth-field-group' }, [
        el('div', { class: 'auth-field-lbl' }, [
          el('span', { text: t('무인 PIN') }),
        ]),
        pinInput,
      ]));
    }
    if (requireTotp) {
      otpInput = el('input', {
        type: 'text',
        class: 'field auth-inp auth-otp-inp mono',
        id: 'sp-otp-input',
        placeholder: '000 000',
        autocomplete: 'one-time-code',
        inputMode: 'numeric',
        maxLength: 12,
      });
      fields.push(el('label', { class: 'auth-field-group' }, [
        el('div', { class: 'auth-field-lbl' }, [
          el('span', { text: t('2차 인증 OTP (6자리)') }),
        ]),
        otpInput,
      ]));
      fields.push(el('p', {
        class: 'sp-note',
        text: t('인증 앱에 지금 보이는 6자리 코드입니다 · 방금 쓴 코드는 다시 쓸 수 없으니 다음 코드를 입력하세요'),
      }));
    }
    fields.push(errEl, clockEl);

    let submitting = false;
    let closed = false; // the answer can come after the window was closed: `isClosed` stops the steps behind it
    let dialogRef = null;

    const clearInputs = () => {
      if (pinInput) pinInput.value = '';
      if (otpInput) otpInput.value = '';
    };

    const submitBtn = el('button', {
      type: 'button',
      class: 'btn primary',
      text: confirmLabel || t('잠금 해제'),
      on: { click: () => doSubmit() },
    });

    const doSubmit = async () => {
      if (submitting) return;
      const pinVal = pinInput ? pinInput.value.trim() : null;
      const otpVal = otpInput ? otpInput.value.trim() : null;
      if (requirePin && !pinVal) {
        errEl.textContent = t('무인 PIN을 입력하세요');
        errEl.hidden = false;
        pinInput.focus();
        return;
      }
      if (requireTotp && (!otpVal || otpVal.replace(/[\s-]/g, '').length !== 6)) {
        errEl.textContent = t('6자리 OTP 코드를 입력하세요');
        errEl.hidden = false;
        otpInput.focus();
        return;
      }
      submitting = true;
      submitBtn.disabled = true;
      errEl.hidden = true;
      clockEl.hidden = true;
      try {
        await onSubmit({ pin: pinVal, otp: otpVal, isClosed: () => closed });
        clearInputs();
        if (dialogRef) dialogRef.close('ok');
      } catch (e) {
        if (closed) return;
        errEl.textContent = TD.ipc ? TD.ipc.errText(e) : String(e?.message || e);
        errEl.hidden = false;
        if (requireTotp) {
          let liveHostUnix = 0;
          if (typeof fetchHostUnix === 'function') {
            try {
              const fresh = await fetchHostUnix();
              if (Number.isFinite(fresh) && fresh > 0) {
                recordHostClock(fresh);
                liveHostUnix = fresh;
              }
            } catch (_) {
              // Fall back to monotonic offset from the last observed host clock.
            }
          }
          if (!liveHostUnix) {
            if (openedAnchor && openedAnchor.hostUnix > 0) {
              const elapsedSec = Math.max(0, Math.floor((nowMs() - openedAnchor.atMs) / 1000));
              liveHostUnix = openedAnchor.hostUnix + elapsedSec;
            } else {
              liveHostUnix = currentHostUnix(hostUnix);
            }
          }
          if (liveHostUnix > 0) {
            const clk = formatHostClock(liveHostUnix);
            if (clk) {
              clockEl.textContent = t('이 PC의 현재 시각: {time} (시계 오차가 크면 OTP가 맞지 않을 수 있습니다)', { time: clk });
              clockEl.hidden = false;
            }
          }
        }
        if (otpInput) { otpInput.value = ''; otpInput.focus(); }
        else if (pinInput) { pinInput.select(); pinInput.focus(); }
      } finally {
        submitting = false;
        submitBtn.disabled = false;
      }
    };

    const onKey = (e) => {
      if (e.key === 'Enter') {
        e.preventDefault();
        doSubmit();
      }
    };
    if (pinInput) pinInput.addEventListener('keydown', onKey);
    if (otpInput) otpInput.addEventListener('keydown', onKey);

    const footLeft = [];
    if (allowRecovery && typeof onRecover === 'function') {
      footLeft.push(el('button', {
        type: 'button',
        class: 'btn ghost sm',
        text: t(recovery.button),
        disabled: Boolean(remoteSession),
        attrs: { 'data-tip': t(remoteSession ? recovery.tipRemote : recovery.tip) },
        on: {
          click: () => {
            if (remoteSession) return;
            clearInputs();
            if (dialogRef) dialogRef.close('recover');
            onRecover();
          },
        },
      }));
    }

    const cancelBtn = el('button', {
      type: 'button',
      class: 'btn ghost',
      text: t('취소'),
      on: { click: () => { if (dialogRef) dialogRef.close('cancel'); } },
    });

    const foot = footLeft.length > 0
      ? el('div', { class: 'dlg-f sp-gate-foot' }, [
          el('div', { class: 'sp-gate-foot-l' }, footLeft),
          el('div', { class: 'sp-gate-foot-r' }, [cancelBtn, submitBtn]),
        ])
      : el('div', { class: 'dlg-f' }, [cancelBtn, submitBtn]);

    dialogRef = TD.dialog({
      size: 'sm',
      class: 'auth-modal sp-gate-dlg',
      title: title || t('설정 잠금 해제'),
      body: el('div', { class: 'dlg-b sp-gate-body' }, fields),
      foot,
      initialFocus: pinInput || otpInput || submitBtn,
      onClose: () => {
        closed = true;
        clearInputs();
        onClose?.();
      },
    });
    return dialogRef;
  }

  /* 서비스 모드 복구는 승격 도우미(UAC)가, 인앱 모드 복구는 앱이 직접 호스트를 멈추고 로컬 설정만 되돌림 */
  const RECOVERY_TEXT = {
    service: {
      button: '관리자 복구',
      tip: 'PIN이나 OTP를 분실했을 때 관리자 권한(UAC)으로 안전하게 초기화합니다',
      tipRemote: '원격 연결을 모두 끊은 뒤 관리자 권한으로 복구할 수 있습니다',
      title: '설정 보호 관리자 복구',
      message: 'Windows 관리자 권한(UAC)으로 설정 보호를 기본값(설정 잠금 꺼짐 · 원격 연결 중 설정 변경은 모든 PC)으로 되돌립니다.',
      note: '안전하게 초기화하기 위해 원격 허용과 로그인 전 접속이 함께 꺼지며, 일반 화면·언어 설정은 그대로 유지됩니다. 원격 세션이 모두 종료된 상태에서만 실행할 수 있습니다.',
      unreadable: '저장된 PIN을 이 PC에서 읽을 수 없어 이 창이 열렸다면 위 항목을 선택하세요. 복구한 뒤 PIN을 다시 설정해야 합니다.', // only the service tells such a PIN from a lost one
      confirm: '관리자 권한으로 복구',
      done: '관리자 권한으로 설정 보호를 초기화했습니다',
    },
    inApp: {
      button: '설정 보호 복구',
      tip: 'PIN이나 OTP를 분실했을 때 호스트를 중지하고 설정 보호를 초기화합니다',
      tipRemote: '원격 연결을 모두 끊은 뒤 설정 보호를 복구할 수 있습니다',
      title: '설정 보호 복구',
      message: '이 PC의 앱에 저장된 설정 보호를 기본값(설정 잠금 꺼짐 · 원격 연결 중 설정 변경은 모든 PC)으로 되돌립니다.',
      note: '안전하게 초기화하기 위해 호스트가 중지되어 원격 허용이 꺼지고 24시간 인증 유지도 모두 해제되며, 일반 화면·언어 설정은 그대로 유지됩니다. 원격 세션이 모두 종료된 상태에서만 실행할 수 있습니다.',
      confirm: '호스트 중지 후 초기화',
      done: '호스트를 중지하고 설정 보호를 초기화했습니다',
    },
  };
  // localAuthSupported 는 시스템 서비스가 응답한 스냅숏에서만 true (인앱 응답은 false 이거나 생략)
  const recoveryText = (access) => RECOVERY_TEXT[access && access.localAuthSupported === true ? 'service' : 'inApp'];

  function openRecoveryDialog({ access, t: customT, onConfirm, remoteConnected, clear = false }) {
    const t = makeTranslator(customT);
    const text = recoveryText(access);
    const errEl = el('div', { class: 'err-msg', attrs: { role: 'alert', 'aria-live': 'polite' }, hidden: true });
    const clearChk = el('input', { type: 'checkbox', id: 'sp-recover-clear', checked: clear });
    const body = el('div', { class: 'dlg-b sp-gate-body' }, [
      el('p', {
        class: 'sp-gate-msg',
        text: t(text.message),
      }),
      el('p', {
        class: 'sp-note',
        text: t(text.note),
      }),
      el('label', { class: 'sp-recover-check' }, [
        clearChk,
        el('span', { text: t('분실했거나 이 PC에서 읽을 수 없는 무인 PIN 및 2차 인증 OTP도 함께 삭제') }),
      ]),
      text.unreadable ? el('p', { class: 'sp-note', id: 'sp-recover-unreadable', text: t(text.unreadable) }) : null,
      errEl,
    ].filter(Boolean));
    if (text.unreadable) clearChk.setAttribute('aria-describedby', 'sp-recover-unreadable');

    // 원격 연결이 있으면 복구가 거부되므로, 본인 확인과 UAC 를 묻기 전에 막음
    const blocked = () => {
      if (!remoteConnected?.()) return false;
      errEl.textContent = t(text.tipRemote);
      errEl.hidden = false;
      confirmBtn.disabled = true;
      return true;
    };
    let busy = false;
    let closed = false;
    let dialogRef = null;
    const confirmBtn = el('button', {
      type: 'button',
      class: 'btn danger',
      text: t(text.confirm),
      on: {
        click: async () => {
          if (busy || blocked()) return;
          busy = true;
          confirmBtn.disabled = true;
          errEl.hidden = true;
          try {
            await onConfirm(Boolean(clearChk.checked), () => closed);
            if (dialogRef) dialogRef.close('ok');
          } catch (e) {
            const problem = TD.ipc ? TD.ipc.errText(e) : String(e?.message || e);
            if (closed) {
              TD.toast?.(problem, 'err', { key: 'set:recover' }); // 이미 시작한 복구의 결과는 창을 닫아도 알림
              return;
            }
            errEl.textContent = problem;
            errEl.hidden = false;
          } finally {
            busy = false;
            confirmBtn.disabled = false;
          }
        },
      },
    });
    const cancelBtn = el('button', {
      type: 'button',
      class: 'btn ghost',
      text: t('취소'),
      on: { click: () => { if (dialogRef) dialogRef.close('cancel'); } },
    });

    blocked();
    dialogRef = TD.dialog({
      size: 'sm',
      class: 'auth-modal sp-gate-dlg',
      title: t(text.title),
      body,
      foot: el('div', { class: 'dlg-f' }, [cancelBtn, confirmBtn]),
      initialFocus: cancelBtn,
      onClose: () => { closed = true; },
    });
    return dialogRef;
  }

  /* 안내 + 동작 버튼 하나. 동작이 실패하면 창을 닫지 않고 이유를 그 자리에 보여 줌 */
  function openNoticeDialog({ t, title, message, note, actionLabel, onAction, problemOf, onDone, problem: known = '', help = null, retried = false }) {
    const errEl = el('div', { class: 'err-msg', attrs: { role: 'alert', 'aria-live': 'polite' }, hidden: !known, text: known });
    // 다시 시도해도 안 될 때만 보임: 이 창 안에서 더 할 수 있는 일
    const helpEl = help?.text ? el('p', { class: 'sp-note', attrs: { role: 'status' }, hidden: !retried, text: help.text }) : null;
    const helpBtn = help ? el('button', { type: 'button', class: 'btn ghost', hidden: !retried, text: help.label, on: { click: () => { if (!busy) { if (!help.stays) dialogRef.close('help'); help.run(); } } } }) : null;
    let busy = false;
    let closed = false;
    let dialogRef = null;
    const fail = (text) => {
      if (closed) {
        TD.toast?.(text, 'err', { key: 'set:gate' });
        return;
      }
      errEl.textContent = text;
      errEl.hidden = false;
      for (const more of [helpEl, helpBtn]) if (more) more.hidden = false;
      actionBtn.disabled = false;
      actionBtn.focus();
    };
    const run = async () => {
      if (busy) return;
      busy = true;
      actionBtn.disabled = true;
      errEl.hidden = true;
      try {
        const result = await onAction();
        const problem = problemOf ? problemOf(result) : '';
        if (problem) {
          fail(problem);
          return;
        }
        if (closed) return; // 기다리는 동안 사용자가 닫았으면 설정을 열지 않음
        dialogRef.close('done');
        await onDone?.(result);
      } catch (e) {
        fail(TD.ipc ? TD.ipc.errText(e) : String(e?.message || e));
      } finally {
        busy = false;
      }
    };
    const actionBtn = actionLabel
      ? el('button', { type: 'button', class: 'btn primary', text: actionLabel, on: { click: run } })
      : null;
    const closeBtn = el('button', {
      type: 'button',
      class: 'btn ghost',
      text: t('닫기'),
      on: { click: () => { if (dialogRef) dialogRef.close('close'); } },
    });
    dialogRef = TD.dialog({
      size: 'sm',
      class: 'auth-modal sp-gate-dlg',
      title,
      body: el('div', { class: 'dlg-b sp-gate-body' }, [
        el('p', { class: 'sp-gate-msg', text: message }),
        note ? el('p', { class: 'sp-note', text: note }) : null,
        helpEl,
        errEl,
      ].filter(Boolean)),
      foot: el('div', { class: 'dlg-f' }, [helpBtn, closeBtn, actionBtn].filter(Boolean)),
      initialFocus: closeBtn,
      onClose: () => { closed = true; },
    });
    return dialogRef;
  }

  /* The recovery is done, but the PIN stayed. The settings are open now, so this is the only place to recover once more.
     It stays until the user closes it or the PIN is deleted. */
  function openPinKeptDialog({ access, t: customT, onConfirm, remoteConnected }) {
    const t = makeTranslator(customT);
    const notice = openNoticeDialog({
      t,
      title: t('설정 보호 복구'),
      message: t(TD.i18n.CODES['settings.recoveryPinWorks']),
      help: {
        label: t('PIN과 OTP 삭제…'),
        stays: true,
        run: () => openRecoveryDialog({ access, t, remoteConnected, clear: true, onConfirm: async (...args) => { await onConfirm(...args); notice.close('done'); } }),
      },
      retried: true,
    });
    return notice;
  }

  const GATE_STATES = ['allowed', 'unsupported', 'authenticationRequired', 'blockedByRemote', 'recoveryRequired'];

  function openGateDialog({
    access, problem, retried, byService, fetchHostUnix, t: customT, onUnlock, onPause, onPaused, onRetry, onAccess, onRecover, remoteConnected,
  }) {
    const t = makeTranslator(customT);
    if (access && access.hostUnix) recordHostClock(access.hostUnix);
    const gate = access && access.gate ? access.gate : { state: 'unavailable' };

    if (gate.state === 'authenticationRequired') {
      // An unlock is checked against what a change that lowers the protection needs. That can be more than the gate names.
      const weaken = access.weakenGate?.state === 'authenticationRequired' ? access.weakenGate : {};
      const locked = lockAsks(access);
      return openVerifyDialog({
        title: locked ? t('설정 잠금 해제') : t('설정 열기 전 확인'),
        reason: locked ? t('이 PC의 설정이 잠겨 있습니다.') : t('원격 연결 중에 이 PC의 설정을 열려면 확인이 필요합니다.'),
        result: '{what} 입력하면 설정이 열립니다.',
        requirePin: Boolean(gate.pin || weaken.pin),
        requireTotp: Boolean(gate.totp || weaken.totp),
        remoteSession: Boolean(gate.remoteSession),
        hostUnix: access.hostUnix,
        fetchHostUnix,
        allowRecovery: true,
        recovery: recoveryText(access),
        confirmLabel: locked ? t('잠금 해제') : t('확인 후 열기'),
        t,
        onSubmit: onUnlock,
        onRecover: () => openRecoveryDialog({ access, t, onConfirm: onRecover, remoteConnected }),
      });
    }

    if (gate.state === 'blockedByRemote') {
      return openNoticeDialog({
        t,
        title: t('원격 연결 중에는 설정을 열 수 없음'),
        message: t('현재 원격 세션에서는 설정창에 접근할 수 없습니다.'),
        note: t('연결한 PC가 신뢰한 PC가 아니거나, 원격 연결 중 설정 변경이 허용되지 않습니다. 이 PC에서 직접 바꾸려면 화면 공유를 일시 중지한 뒤 여세요.'),
        actionLabel: gate.canPause ? t('화면 일시정지 후 설정 열기') : '',
        onAction: onPause,
        onDone: onPaused,
      });
    }

    if (gate.state === 'recoveryRequired') {
      return openRecoveryDialog({ access, t, onConfirm: onRecover, remoteConnected });
    }

    if (gate.state === 'allowed' || gate.state === 'unsupported') return null;

    // 'unavailable', no answer and any state this build does not know: never treat it as open, and never fail silently.
    const unread = t('아직 확인하지 못했습니다 · 잠시 후 다시 시도하세요');
    return openNoticeDialog({
      t,
      title: t('설정을 지금 열 수 없음'),
      message: t('설정을 열어도 되는 상태인지 확인하지 못했습니다.'),
      note: t('안전을 위해 확인될 때까지 설정을 열지 않습니다. 잠시 후 다시 시도해 주세요.'),
      actionLabel: onRetry ? t('다시 시도') : '',
      onAction: onRetry,
      problem,
      help: onRecover ? {
        text: byService
          ? t('계속 확인되지 않으면 Windows 서비스 앱에서 TailnetDeskSvc가 실행 중인지 확인하세요. 실행 중인데도 같으면 이 PC의 관리자가 설정 보호를 복구할 수 있습니다.')
          : t('계속 확인되지 않으면 앱을 다시 시작하세요. 그래도 같으면 이 PC에서 설정 보호를 복구할 수 있습니다.'),
        label: t(RECOVERY_TEXT[byService ? 'service' : 'inApp'].button),
        run: () => openRecoveryDialog({ access: { localAuthSupported: byService === true }, t, onConfirm: onRecover, remoteConnected }),
      } : null,
      retried,
      // It was not known whose settings these are, and this answer tells it: a new window, for that side.
      problemOf: (next) => (GATE_STATES.includes(next?.gate?.state) || (byService === null && next) ? '' : unread),
      onDone: (next) => onAccess(next, GATE_STATES.includes(next?.gate?.state) ? '' : unread),
    });
  }

  TD.settingsAccess = {
    REMOTE_OPTIONS,
    LOCAL_MODES,
    localFactors,
    lockAsks,
    isLocalStrengthening,
    recordHostClock,
    currentHostUnix,
    renderProtectionControls,
    openVerifyDialog,
    openRecoveryDialog,
    openPinKeptDialog,
    recoveryText,
    openGateDialog,
  };
})();

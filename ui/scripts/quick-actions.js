/* Remote chords run via a stored action ID. Local commands stay in this viewer. */
(() => {
  'use strict';
  const TD = window.TD;
  const { $, $$, h, ib, icon, t, ipc, scancodes } = TD;
  const presets = [
    ['desktop', '바탕화면', 'Win+D'], ['switch', '창 전환', 'Alt+Tab'],
    ['activity', '작업 관리자', 'Ctrl+Shift+Esc'], ['history', '클립보드 기록', 'Win+V'],
    ['capture', '화면 캡처', 'Win+Shift+S'], ['window-close', '창 닫기', 'Alt+F4'],
    ['folder', '파일 탐색기', 'Win+E'], ['terminal', '실행', 'Win+R'],
  ];
  const icons = [...presets.map(p => [p[0], p[1]]), ['search', '검색'], ['settings', '설정'],
    ['keyboard', '키보드'], ['star', '별'], ['window', '창']];
  const maxActions = 16;
  const defaultMoveKey = 'F8';
  const defaultViewer = Object.freeze({
    toolbar: 'Ctrl+Alt+Home', cycle: 'Ctrl+Alt+KeyM', dock: 'Ctrl+Alt+KeyQ', search: 'Ctrl+Alt+Space',
    monitor1: 'Ctrl+Alt+Shift+Digit1', monitor2: 'Ctrl+Alt+Shift+Digit2',
    monitor3: 'Ctrl+Alt+Shift+Digit3', monitor4: 'Ctrl+Alt+Shift+Digit4', disconnect: null, detach: 'Alt',
  });
  const viewerCommands = Object.keys(defaultViewer).filter(k => k !== 'detach');
  const keyLabel = id => /^monitor[1-4]$/.test(id) ? t('모니터 {n}', { n: id.slice(-1) }) : t({
    toolbar: '툴바 열기 · 닫기', cycle: '모니터 순환', dock: '독 표시 전환', search: '빠른 액션 검색 및 편집',
    move: '창 옮기기', disconnect: '연결 끊기', detach: '붙은 창 분리',
  }[id]);
  const detachKeys = ['Alt', 'Ctrl', 'Shift'];
  const functionKeys = Array.from({ length: 24 }, (_, i) => 'F' + (i + 1));
  // Keep the previous store shape for the local toolbar shortcut. Only remote
  // actions are displayed, reordered and counted in the dock and its editor.
  const defaultMove = () => ({ position: 0, label: '창 옮기기', icon: 'window', localShortcut: defaultMoveKey });
  const modifiers = { Win: 'MetaLeft', Ctrl: 'ControlLeft', Alt: 'AltLeft', Shift: 'ShiftLeft' };
  const modScan = new Map([[91, 'Win'], [92, 'Win'], [29, 'Ctrl'], [56, 'Alt'], [42, 'Shift'], [54, 'Shift']]);
  const keyboardName = code => ({ Escape: 'Esc', Delete: 'Del' }[code] || code.replace(/^(Digit|Key)/, ''));
  const punctuation = new Map([
    ['Backquote', '\x60'], ['Minus', '-'], ['Equal', '='], ['BracketLeft', '['], ['BracketRight', ']'],
    ['Backslash', '\\'], ['Semicolon', ';'], ['Quote', "'"], ['Comma', ','], ['Period', '.'], ['Slash', '/'],
  ]);
  const pretty = value => value ? value.replace(/[A-Za-z0-9]+$/, code =>
    punctuation.get(code) || code.replace(/^(?:Digit(?=\d$)|Key(?=[A-Z]$))/, '')) : '';
  const displayName = a => presets.some(([id, label]) => a.id === id && a.label === label)
    ? t(a.label) : a.label;
  const sharedCommand = (cfg, key) => key && (cfg.moveWindow.localShortcut === key ? 'move' :
    viewerCommands.find(id => cfg.viewerShortcuts[id] === key));
  // viewer.js handles this key itself in split view. Only new assignments are refused: a stored one must still load.
  const reservedName = key => (key === 'Ctrl+Alt+KeyZ' ? t('모니터 확대') : '');
  // Ctrl, Alt, Shift and Win are let go after many other things, such as the magnifier. That must never end the connection.
  const modifiersOnly = key => !!key && modifierNames.includes(key.split('+').at(-1));
  const tooltip = (a, cfg) => [displayName(a), a.keysDisplay,
    !sharedCommand(cfg, a.localShortcut) && pretty(a.localShortcut)].filter(Boolean).join(' · ');
  // Editor rows already show both parts, so this tip only appears when one of them is cut off.
  const entryTip = a => [displayName(a) || t('새 액션'), a.keysDisplay].filter(Boolean).join(' · ');
  const text = (s, max) => typeof s === 'string' && s.trim() && [...s].length <= max && !/[\x00-\x1f\x7f-\x9f]/.test(s);
  const exact = (o, fields) => o && Object.keys(o).sort().join(' ') === fields;

  // Local bindings name physical keys. They are independent of the remote
  // scancode table and never become a remote key chord or a global hotkey.
  const modifierNames = ['Ctrl', 'Alt', 'Shift', 'Win'];
  const modifierCode = new Map([
    ['ControlLeft', 'Ctrl'], ['ControlRight', 'Ctrl'], ['AltLeft', 'Alt'], ['AltRight', 'Alt'],
    ['ShiftLeft', 'Shift'], ['ShiftRight', 'Shift'], ['MetaLeft', 'Win'], ['MetaRight', 'Win'],
  ]);
  const fallbackCode = new Map([
    ['Control', 'ControlLeft'], ['Alt', 'AltLeft'], ['AltGraph', 'AltRight'], ['Shift', 'ShiftLeft'],
    ['Meta', 'MetaLeft'], [' ', 'Space'], ['HangulMode', 'Lang1'], ['HanjaMode', 'Lang2'],
    ...Array.from(punctuation, ([code, key]) => [key, code]),
  ]);
  // Match canonical_shortcut in actions.rs. Validate the identifier format,
  // not a list of keyboards, modifier combinations or available commands.
  const physical = code => /^[A-Z][A-Za-z0-9]{1,63}$/.test(code)
    && !/^(?:Unidentified|Process|F0\d*|Key[a-z]|Digit)$/.test(code) && !modifierCode.has(code);
  const alias = code => /^[A-Z]$/.test(code) ? 'Key' + code : /^\d$/.test(code) ? 'Digit' + code : code;
  function canonical(raw) {
    if (typeof raw !== 'string' || !raw || raw.length > 83) return null;
    const parts = raw.split('+');
    if (!parts.at(-1)) return null;
    const code = modifierNames.includes(parts.at(-1)) ? '' : alias(parts.pop());
    const mods = modifierNames.filter(m => parts.includes(m));
    if (mods.length !== parts.length || (code && !physical(code))) return null;
    if (code) mods.push(code);
    return mods.join('+');
  }
  function eventCode(e) {
    if (e.code === 'AltRight' && e.key === 'HangulMode') return 'Lang1';
    if (e.code === 'ControlRight' && e.key === 'HanjaMode') return 'Lang2';
    if (e.code && e.code !== 'Unidentified') return e.code;
    const key = e.key || '';
    return fallbackCode.get(key) || alias(/^[a-z]$/.test(key) ? key.toUpperCase() : key);
  }
  function shortcutOf(e) {
    const code = eventCode(e);
    const mod = modifierCode.get(code);
    // A modifier tap fires on release so Ctrl can coexist with Ctrl+X.
    if (mod ? e.type !== 'keyup' : e.type === 'keyup' || !physical(code)) return null;
    const prefix = (e.ctrlKey || mod === 'Ctrl' ? 'Ctrl+' : '') + (e.altKey || mod === 'Alt' ? 'Alt+' : '')
      + (e.shiftKey || mod === 'Shift' ? 'Shift+' : '') + (e.metaKey || mod === 'Win' ? 'Win+' : '');
    return mod ? prefix.slice(0, -1) : prefix + code;
  }
  function recorder(assign) {
    let pending = false;
    return e => {
      if (e.repeat || (e.type === 'keyup' && (!pending || !modifierCode.has(eventCode(e))))) return;
      pending = e.type === 'keydown' && modifierCode.has(eventCode(e));
      if (!pending) assign(shortcutOf(e));
    };
  }
  function chordError(keys) {
    const invalid = '수정키와 일반 키를 함께 선택하세요';
    if (!Array.isArray(keys) || keys.length < 4 || keys.length > 16 || keys.length % 2) return invalid;
    const down = keys.slice(0, keys.length / 2);
    const seen = new Set();
    for (const [i, d] of down.entries()) {
      const u = keys[keys.length - i - 1];
      if (![d, u].every(k => exact(k, 'extended pressed scancode virtualKey')
        && typeof k.extended === 'boolean' && Number.isInteger(k.scancode) && k.scancode >= 0 && k.scancode <= 65535
        && (k.virtualKey === null ? k.scancode !== 0 : Number.isInteger(k.virtualKey) && k.virtualKey >= 0 && k.virtualKey <= 65535))
        || d.pressed !== true || u.pressed !== false || d.scancode !== u.scancode || d.extended !== u.extended || d.virtualKey !== u.virtualKey
        || modScan.has(d.scancode) !== (i < down.length - 1)) return invalid;
      const id = d.scancode + '/' + d.extended;
      if (seen.has(id)) return invalid;
      seen.add(id);
    }
    const has = (scans, vks) => down.some(k => scans.includes(k.scancode & 255) || vks.includes(k.virtualKey));
    if ((has([29], [17,162,163]) && has([56], [18,164,165]) && has([83], [46]))
      || (has([91,92], [91,92]) && has([38], [76]))) return 'Ctrl+Alt+Del과 Win+L은 사용할 수 없습니다';
    return '';
  }
  function normalize(config) {
    if (exact(config, 'actions columns mode side') || exact(config, 'actions columns mode side viewerShortcuts'))
      config = { ...config, moveWindow: defaultMove() };
    if (exact(config, 'actions columns mode moveWindow side')) config = { ...config, viewerShortcuts: defaultViewer };
    if (!exact(config, 'actions columns mode moveWindow side viewerShortcuts') || !['drawer', 'pinned', 'hidden'].includes(config.mode)
      || !['right', 'left'].includes(config.side) || ![1, 2].includes(config.columns)
      || !Array.isArray(config.actions) || config.actions.length > maxActions) throw Error('빠른 액션을 저장하지 못했습니다');
    const ids = new Set(), assigned = new Set();
    function unique(value) {
      if (value === null) return null;
      const key = canonical(value);
      if (!key) throw Error('지원하지 않는 단축키입니다');
      if (assigned.has(key)) throw Error('이미 사용 중인 단축키입니다');
      assigned.add(key);
      return key;
    }
    // The backend leaves this one out while no key is set.
    config = { ...config, viewerShortcuts: { disconnect: null, ...config.viewerShortcuts } };
    if (!exact(config.viewerShortcuts, Object.keys(defaultViewer).sort().join(' ')) || !detachKeys.includes(config.viewerShortcuts.detach))
      throw Error('지원하지 않는 단축키입니다');
    const viewerShortcuts = { ...config.viewerShortcuts };
    if (modifiersOnly(canonical(viewerShortcuts.disconnect))) viewerShortcuts.disconnect = null;
    for (const id of viewerCommands) viewerShortcuts[id] = unique(viewerShortcuts[id]);
    function validated(a, fields) {
      if (!a || typeof a !== 'object' || !text(a.icon, 64) || !/^[a-zA-Z0-9_-]+$/.test(a.icon))
        throw Error('빠른 액션을 저장하지 못했습니다');
      if (Object.hasOwn(a, 'iconPng')) {
        if (!TD.actionIcons.validCopy(a.iconPng)) throw Error('이미지를 읽지 못했습니다. 다른 파일을 선택하세요.');
        fields = fields.replace('icon ', 'icon iconPng ');
      }
      if (!exact(a, fields)) throw Error('빠른 액션을 저장하지 못했습니다');
      if (!text(a.label, 64)) throw Error('이름을 1~64자로 입력하세요');
      return { ...a, localShortcut: unique(a.localShortcut) };
    }
    const moveWindow = validated(config.moveWindow, 'icon label localShortcut position');
    if (!Number.isInteger(moveWindow.position) || moveWindow.position < 0 || moveWindow.position > config.actions.length)
      throw Error('빠른 액션을 저장하지 못했습니다');
    // Local commands take precedence. Preserve a matching peer binding so it
    // works again if the common shortcut is later reassigned or cleared.
    assigned.clear();
    const actions = config.actions.map(raw => {
      const a = validated(raw, 'doubleClickConfirm icon id keys keysDisplay label localShortcut');
      if (!text(a.id, 96) || ids.has(a.id) || !text(a.keysDisplay, 128)
        || typeof a.doubleClickConfirm !== 'boolean') throw Error('빠른 액션을 저장하지 못했습니다');
      const error = chordError(a.keys);
      if (error) throw Error(error);
      ids.add(a.id);
      return a;
    });
    return { ...config, actions, moveWindow, viewerShortcuts };
  }
  // Mock storage predates the native version envelope. Only upgrade reads,
  // so a user can still explicitly reassign the old default after migration.
  function fromStored({ version = 2, ...config }) {
    if (![1, 2, 3, 4, 5].includes(version)) throw Error('빠른 액션을 불러오지 못했습니다');
    if (version < 3 && canonical(config.moveWindow?.localShortcut) === 'Ctrl+Alt+KeyG') {
      config.moveWindow = { ...config.moveWindow, localShortcut: defaultMoveKey };
    }
    return normalize(config);
  }
  function chord(mods, code) {
    const down = [...mods.map(m => modifiers[m]), code].map(c => ({ ...scancodes.fromCode(c), pressed: true }));
    return { keys: down.concat(down.slice().reverse().map(k => ({ ...k, pressed: false }))),
      keysDisplay: [...mods, keyboardName(code)].join('+') };
  }
  function preset(value) {
    const parts = value.split('+'), key = parts.pop();
    return chord(parts, key === 'Esc' ? 'Escape' : key.length === 1 ? 'Key' + key : key);
  }
  function defaults() {
    return { mode: 'drawer', side: 'right', columns: 1, moveWindow: defaultMove(), viewerShortcuts: { ...defaultViewer }, actions: presets.slice(0, 6).map(([id, label, keys], i) =>
      ({ id, label, icon: id, ...preset(keys), localShortcut: 'Ctrl+Alt+Digit' + (i + 1), doubleClickConfirm: id === 'window-close' })) };
  }

  const options = [
    ['mode', '표시 방식', [['drawer', '서랍'], ['pinned', '항상 표시'], ['hidden', '숨김']]],
    ['side', '위치', [['right', '오른쪽'], ['left', '왼쪽']]],
    ['columns', '열 수', [[1, '1열'], [2, '2열']]],
  ];
  function settings(config, pick) {
    return options.map(([field, label, values]) => {
      const seg = TD.seg(t(label), values.map(([value, key]) => ({ value, label: t(key) })), config[field], value => pick(field, value));
      seg.dataset.field = field;
      return h('div', { class: 'qa-setting' }, [h('span', { text: t(label) }), seg]);
    });
  }
  const button = (label, click, id, cls = '') => h('button', { type: 'button', id, class: 'btn ' + cls, text: t(label), on: { click } });
  const actionIcon = a => icons.some(([name]) => name === a.icon) ? a.icon : 'keyboard';
  const glyph = a => a.iconPng ? h('img', { class: 'qa-image', attrs: {
    alt: '', draggable: 'false', src: 'data:image/png;base64,' + a.iconPng,
  } }) : icon(actionIcon(a));
  const actionData = (a, cfg) => ({ normal: tooltip(a, cfg), aid: a.id });
  const nameSpan = a => h('span', { class: 'ell', text: displayName(a) });

  function create({ blocked, run, focusCanvas, closeTop, moveWindow, moveBlock, onMoveShortcut, peerName,
    canReveal = () => true, barInput, clickOnly = () => false, retractMs = 350, sharedSettings = () => [],
    viewerCommands: getViewerCommands = () => [], canSearch = () => true, onSearchClose = () => {} }) {
    const dock = $('#qa-dock'), rail = $('#rail'), tab = $('#rail-tab'), pop = $('#rail-pop'), launcher = $('#b-actions');
    let peer, config, sequence = 0, loading = false, saving = false, running = false, armed = null, timer, grace;
    let palette, searchRequest = 0, editor, previous = 'drawer', heldOpen = false, inside = false, suppressHover = false;
    const position = TD.edgePosition.create({
      field: 'actionsY', place: scheduleDock, allowed: canReveal, ...barInput,
      dropped() {
        inside = dock.matches(':hover');
        leave();
      },
    });
    let dockFrame = 0, centerY = innerHeight / 2, toolbar = null, lastBar = null;
    function avoidToolbar(bar = lastBar) {
      lastBar = bar;
      const r = bar && dock.getBoundingClientRect();
      toolbar = bar && r.left < bar.right && r.right > bar.left ? bar : null;
      // Reflow the scrollable actions rather than hiding Close behind a wide
      // toolbar. Both the closed cue and the open rail use this same box.
      const room = toolbar ? Math.max(toolbar.top, innerHeight - toolbar.bottom) - 16 : innerHeight;
      if (dock.style.getPropertyValue('--qa-room') !== room + 'px') dock.style.setProperty('--qa-room', room + 'px');
      scheduleDock();
    }
    function travel() {
      const height = dock.offsetHeight, free = Math.max(0, innerHeight - height);
      let top = position.offset(free, free / 2);
      if (toolbar && top < toolbar.bottom && top + height > toolbar.top) {
        const above = toolbar.top - height, below = toolbar.bottom;
        top = above >= 0 && (below > free || top - above < below - top) ? above : Math.min(below, free);
      }
      return { travel: free, top };
    }
    function placeDock() {
      dockFrame = 0;
      if (dock.hidden) return;
      const { top, travel: free } = travel();
      centerY = top + (innerHeight - free) / 2;
      const room = pop.hidden ? 0 : pop.offsetHeight / 2 + 12;
      const shift = Math.max(room, Math.min(innerHeight - room, centerY)) - centerY;
      dock.style.setProperty('--qa-center', centerY + 'px');
      pop.style.setProperty('--qa-shift', shift + 'px');
    }
    function scheduleDock() {
      if (!dockFrame) dockFrame = requestAnimationFrame(placeDock);
    }
    const sizes = new ResizeObserver(() => avoidToolbar());
    sizes.observe(dock);
    sizes.observe(pop);
    window.addEventListener('resize', scheduleDock);
    position.bind(tab, travel);
    const cue = TD.edgeCue(tab, e => (dock.dataset.side === 'left' ? e.clientX : innerWidth - e.clientX) <= 48 &&
      Math.abs(e.clientY - centerY) <= 54 && canReveal());
    const note = (message, tone = 'warn') => TD.toast(t(message), tone, { key: 'actions' });
    // Say what failed and why. A stored record that is not valid has no other reason to give.
    const failed = (message, e) => {
      const why = ipc.errText(e);
      TD.toast(t(message) + (why === t('빠른 액션을 저장하지 못했습니다') ? '' : ' · ' + why), 'err', { key: 'actions' });
    };
    const moveShortcut = () => pretty(config?.moveWindow.localShortcut);
    function boundModifiers(cfg) {
      const keys = cfg?.viewerShortcuts || defaultViewer;
      const bindings = viewerCommands.map(id => keys[id]);
      if (cfg) bindings.push(cfg.moveWindow.localShortcut, ...cfg.actions.map(a => a.localShortcut));
      return new Set(bindings.filter(Boolean).flatMap(key => key.split('+')).filter(key => modifierNames.includes(key)));
    }
    let heldModifiers = boundModifiers();
    const reason = local => (local ? moveBlock() : t(blocked())) || (loading || saving || running ? t('처리 중…') : '');
    function expand(open, keep = false) {
      clearTimeout(grace);
      const shown = config?.mode === 'pinned' || (open && config?.mode === 'drawer');
      heldOpen = shown && keep && config.mode === 'drawer';
      if (!shown && !rail.inert && inside) suppressHover = true;
      tab.inert = shown || tab.hidden;
      if (tab.inert) cue.hide();
      if (!shown) {
        pop.hidden = true;
        $('#rail-settings')?.setAttribute('aria-expanded', 'false');
      }
      dock.classList.toggle('open', shown);
      dock.classList.toggle('held', heldOpen);
      rail.inert = !shown;
      for (const button of [tab, launcher]) {
        if (!button) continue;
        const label = shown ? '빠른 액션 닫기' : '빠른 액션 열기';
        button.setAttribute('aria-expanded', String(shown));
        button.setAttribute('aria-controls', 'rail');
        button.setAttribute('aria-label', t(label));
        button.dataset.tip = button === tab ? t(label) + ' · ' + t('위아래로 끌어 이동') : t(label);
      }
    }
    function leave() {
      clearTimeout(grace);
      if (rail.inert || heldOpen || clickOnly() || config?.mode !== 'drawer') return;
      grace = setTimeout(() => {
        if (!heldOpen && !inside && !clickOnly() && !position.moving() && pop.hidden && !rail.querySelector(':focus-visible')) expand(false);
      }, retractMs);
    }
    function closePop() {
      pop.hidden = true;
      $('#rail-settings')?.setAttribute('aria-expanded', 'false');
      leave();
    }
    function sync() {
      if (!config) return;
      const why = reason(false);
      if (why) disarm();
      for (const b of $$('.qa-action')) {
        b.disabled = !!why;
        b.dataset.tip = why || b.dataset.normal;
        if (armed && b.dataset.aid === armed) b.dataset.tip = t('한 번 더 눌러 실행');
      }
    }
    function disarm() {
      clearTimeout(timer);
      if (armed === null) return;
      armed = null;
      for (const b of $$('.qa-action.armed')) {
        b.classList.remove('armed');
        b.dataset.tip = b.dataset.normal;
      }
    }
    function showSettings() {
      closeTop();
      expand(true, true);
      pop.replaceChildren(...settings(config, (field, value) => {
        if (config[field] !== value) save({ ...config, [field]: value });
      }), ...sharedSettings());
      pop.hidden = false;
      scheduleDock();
      $('#rail-settings').setAttribute('aria-expanded', 'true');
    }
    function draw() {
      if (!config) return;
      position.cancel();
      const { mode, side, columns } = config;
      const hidden = mode === 'hidden';
      const wasOpen = dock.classList.contains('open');
      const keepSettings = !hidden && !pop.hidden;
      const active = document.activeElement;
      const field = pop.contains(active) && active.closest('[data-field]')?.dataset.field;
      const focusLost = dock.contains(active) && active !== tab;
      dock.dataset.mode = mode;
      dock.dataset.side = side;
      dock.dataset.columns = columns;
      dock.hidden = false;
      dock.inert = hidden || TD.dialogOpen();
      tab.hidden = mode !== 'drawer';
      if (tab.hidden) cue.hide();
      tab.dataset.tipPos = side === 'right' ? 'left' : 'right';
      const grid = h('div', { class: 'qa-grid pop-scroll', hidden: !config.actions.length }, config.actions.map(a => {
        const b = ib(actionIcon(a), tooltip(a, config), () => execute(a), { cls: 'qa-action', data: actionData(a, config),
          attrs: { 'data-tip-pos': side === 'right' ? 'left' : 'right' } });
        if (a.iconPng) b.replaceChildren(glyph(a));
        return b;
      }));
      const collapse = h('button', { type: 'button', class: 'ib', id: 'rail-collapse',
        attrs: { 'aria-label': t('빠른 액션 닫기'), 'data-tip': t('빠른 액션 닫기'), 'aria-controls': 'rail' },
        on: { click: () => {
          disarm(); expand(false); cue.reveal(); focusCanvas();
        } } });
      rail.replaceChildren(...(mode === 'drawer' ? [collapse] : []), grid, h('div', { class: 'qa-tools' }, [
        ib('edit', t('편집'), openEditor, { id: 'rail-edit', attrs: { 'aria-haspopup': 'dialog' } }),
        ib('settings', t('독 설정'), e => {
          if (!pop.hidden) { closePop(); return; }
          showSettings();
          if (!e.detail) $('[aria-pressed="true"]', pop)?.focus();
        }, { id: 'rail-settings', attrs: { 'aria-expanded': 'false', 'aria-haspopup': 'dialog', 'aria-controls': 'rail-pop' } }),
      ]));
      if (mode === 'drawer') position.bind(collapse, travel, true);
      const settingsButton = $('#rail-settings');
      position.bind(settingsButton, travel, true);
      settingsButton.dataset.tip = t('독 설정') + ' · ' + t('위아래로 끌어 이동');
      expand(wasOpen, heldOpen);
      avoidToolbar();
      sync();
      if (keepSettings) {
        showSettings();
        if (field) $('[data-field="' + field + '"] [aria-pressed="true"]', pop)?.focus();
      } else if (focusLost || (active === tab && tab.hidden)) {
        if (rail.inert) focusCanvas();
        else initialAction()?.focus();
      }
      palette?.render();
    }
    function adopt(next) {
      // A matching snapshot must keep the action references held by the existing buttons.
      if (JSON.stringify(next) === JSON.stringify(config)) { sync(); return; }
      config = next;
      heldModifiers = boundModifiers(config);
      if (next.mode !== 'hidden') previous = next.mode;
      onMoveShortcut(moveShortcut());
      disarm(); draw(); editor?.changed();
    }
    /* `keep`: nobody has said that the stored actions changed, so those on show stay if they cannot be read. */
    async function load(keep = false) {
      if (loading) keep = false; // The load that this one replaces may be about a change.
      const seq = ++sequence;
      loading = true;
      sync();
      try {
        const next = normalize(await ipc.getQuickActions(peer));
        if (seq !== sequence) return;
        loading = false;
        adopt(next);
      } catch (e) {
        if (seq !== sequence) return;
        loading = false;
        if (keep) { sync(); return; }
        disarm();
        config = null;
        heldModifiers = boundModifiers();
        expand(false);
        onMoveShortcut('');
        dock.hidden = true;
        if (palette && canSearch() && getViewerCommands().length) palette.render();
        else palette?.close();
        editor?.changed();
        failed('빠른 액션을 불러오지 못했습니다', e);
      }
    }
    async function save(next, expected = config) {
      if (loading || saving || !config || expected !== config) return false;
      let checked;
      try { checked = normalize(next); }
      catch (e) { note(e.message); return false; }
      saving = true;
      const seq = sequence;
      sync();
      try {
        const saved = await ipc.saveQuickActions(peer, checked, expected);
        if (seq === sequence) adopt(normalize(saved));
        else await load(); // A change event may arrive before the save response.
        return true;
      } catch (e) {
        failed('빠른 액션을 저장하지 못했습니다', e);
        // This answer means that the stored actions are not the ones on show.
        await load(ipc.errText(e) !== t('빠른 액션 설정이 바뀌었습니다 · 다시 시도하세요'));
        return false;
      } finally { saving = false; sync(); }
    }
    async function execute(a) {
      if (!config) return;
      if (a === config.moveWindow) {
        const why = reason(true);
        if (why) { TD.toast(why, 'warn', { key: 'actions-move' }); return; }
        disarm(); palette?.close(); closePop(); expand(false); closeTop(); focusCanvas();
        return moveWindow();
      }
      if (!config.actions.includes(a) || reason(false)) return;
      if (a.doubleClickConfirm && armed !== a.id) {
        disarm();
        armed = a.id;
        for (const b of $$('.qa-action')) {
          if (b.dataset.aid === armed) { b.classList.add('armed'); b.dataset.tip = t('한 번 더 눌러 실행'); }
        }
        TD.toast(t('한 번 더 눌러 실행'), 'info', { key: 'confirm', ms: 2400 });
        timer = setTimeout(disarm, 2500);
        return;
      }
      disarm();
      palette?.close();
      focusCanvas();
      running = true;
      try {
        const ok = await run(a.id, () => config?.actions.includes(a) && !loading && !saving);
        if (!ok) note('빠른 액션을 실행하지 못했습니다');
      } catch (e) {
        failed('빠른 액션을 실행하지 못했습니다', e);
        await load();
      } finally { running = false; sync(); }
    }
    async function toggle() {
      if (!config) { await load(); if (!config) return; }
      closeTop();
      closePop();
      if (config.mode === 'drawer') {
        // A collapsed drawer opens on the first shortcut, without changing the saved mode.
        const open = rail.inert || !heldOpen;
        expand(open, open);
        focusCanvas();
        return;
      }
      const mode = config.mode === 'hidden' ? previous : 'hidden';
      if (await save({ ...config, mode })) {
        expand(mode !== 'hidden', true);
        focusCanvas();
      }
    }
    const initialAction = () => $('#rail .qa-action:enabled') || $('#rail-edit');
    async function toggleDrawer(e) {
      if (!config) { await load(); if (!config) return; }
      const open = rail.inert;
      closeTop();
      closePop();
      if (config.mode !== 'drawer' && !await save({ ...config, mode: 'drawer' })) return;
      expand(open, open);
      if (open && !e.detail) initialAction()?.focus();
      else focusCanvas();
    }
    tab.addEventListener('click', toggleDrawer);
    launcher?.addEventListener('click', toggleDrawer);
    document.addEventListener('pointermove', e => {
      if (config?.mode !== 'drawer' || e.pointerType !== 'mouse' || e.buttons) return;
      // The edge only reveals the cue. A closed rail opens on the actual tab.
      const next = rail.inert ? tab.contains(e.target) : dock.contains(e.target);
      if (!next) suppressHover = false;
      if (next === inside) return;
      inside = next;
      if (!inside) leave();
      else if (rail.inert && !clickOnly() && !suppressHover && canReveal()) expand(true);
    }, { passive: true });
    document.documentElement.addEventListener('pointerleave', () => {
      inside = suppressHover = false;
      leave();
    });
    dock.addEventListener('focusout', leave);
    rail.addEventListener('keydown', e => {
      if (e.altKey || e.ctrlKey || e.metaKey || e.shiftKey) return;
      const buttons = $$('button:enabled', rail);
      const index = buttons.indexOf(e.target);
      if (index < 0) return;
      const next = { ArrowDown: index + 1, ArrowUp: index - 1, Home: 0, End: buttons.length - 1 }[e.key];
      if (next === undefined) return;
      e.preventDefault();
      buttons[(next + buttons.length) % buttons.length].focus();
    });
    // Handle Escape before tooltips and remote key forwarding.
    window.addEventListener('keydown', e => {
      if (e.key !== 'Escape' || e.ctrlKey || e.altKey || e.metaKey || e.shiftKey || e.repeat || e.defaultPrevented) return;
      if (!(e.target instanceof Element) || TD.dialogOpen() || !canReveal()) return;
      const inDock = dock.contains(e.target);
      if (pop.hidden && !inDock && (rail.inert || config?.mode !== 'drawer' ||
        !(e.target.matches('canvas.rc, body') || launcher?.contains(e.target)))) return;
      // Let the viewer track the prevented key until keyup, including repeats.
      e.preventDefault();
      TD.tooltip.hide();
      if (!pop.hidden) { closePop(); $('#rail-settings').focus(); }
      else { disarm(); expand(false); focusCanvas(); }
    }, true);
    document.addEventListener('pointerdown', e => {
      if (!pop.hidden && !pop.contains(e.target) && !$('#rail-settings')?.contains(e.target)) {
        closePop();
        // Dismissing local settings must not press a remote mouse button.
        if (e.target.matches('canvas.rc')) { e.preventDefault(); e.stopPropagation(); focusCanvas(); }
      }
      if (dock.contains(e.target) || e.target.closest('#qpal')) return;
      disarm();
      if (!launcher?.contains(e.target) && !TD.dialogOpen() && !rail.inert) expand(false);
    }, true);
    window.addEventListener('blur', disarm);
    function closePalette() {
      ++searchRequest;
      palette?.close();
    }
    async function openPalette() {
      if (!canSearch() || TD.dialogOpen()) return;
      const request = ++searchRequest;
      if (!config && !loading && peer) await load();
      if (request !== searchRequest || !canSearch() || TD.dialogOpen()) return;
      if (!config && !getViewerCommands().length) return;
      closePop(); closeTop(); disarm();
      const input = h('input', { class: 'inp', type: 'search' });
      const list = h('div', { class: 'qa-results pop-scroll' });
      let current, shownActions;
      function select(row) {
        current?.classList.remove('current');
        current = row;
        current?.classList.add('current');
        current?.scrollIntoView({ block: 'nearest' });
      }
      function viewerRow({ id, label, icon: glyphName }) {
        return h('button', { type: 'button', data: { viewerCommand: id },
          on: { click: e => {
            if (!canSearch() || !list.contains(e.currentTarget) || !list.isConnected) return;
            const command = getViewerCommands().find(c => c.id === id && c.label === label);
            if (!command || command.disabled || typeof command.run !== 'function') {
              // Keep Enter on the unavailable row until the user changes the selection.
              select(e.currentTarget);
              e.currentTarget.disabled = true;
              input.focus();
              return;
            }
            dialog.close();
            command.run();
          } } }, [
          icon(glyphName), h('span', { class: 'ell', text: label }),
          h('span', { class: 'qa-local', text: t('로컬 뷰어') }),
        ]);
      }
      function render(keepSelection = false) {
        // Only opening the palette or editing the query may pick the first result.
        const previous = keepSelection ? current : null;
        const localId = previous?.dataset.viewerCommand;
        const actionId = previous?.dataset.aid;
        const action = actionId && shownActions.find(a => a.id === actionId);
        let next;
        const query = input.value.trim().toLowerCase();
        const commands = getViewerCommands();
        const hint = !config ? t('뷰어 기능 검색') : commands.length ? t('빠른 액션 및 뷰어 기능 검색') : t('빠른 액션 검색');
        input.placeholder = hint;
        input.setAttribute('aria-label', hint);
        dialog.titleEl.textContent = config ? t('빠른 액션') : t('로컬 뷰어');
        if (list.contains(document.activeElement) || (!config && document.activeElement === edit)) input.focus();
        edit.hidden = !config;
        const exact = [], partial = [];
        // Keep a local choice visible even if the dock loads with an empty query.
        if (query || !config || localId) {
          for (const command of commands) {
            const label = command.label.toLowerCase();
            if (command.disabled || !label.includes(query)) continue;
            const same = localId === command.id && $('.ell', previous).textContent === command.label;
            if (!query && config && !same) continue;
            const row = viewerRow(command);
            if (same) next = row;
            (label === query ? exact : partial).push(row);
          }
        }
        shownActions = config?.actions || [];
        for (const a of shownActions) {
          if (!tooltip(a, config).toLowerCase().includes(query)) continue;
          const group = query && displayName(a).toLowerCase() === query && !reason(false) ? exact : partial;
          const row = h('button', { type: 'button', class: 'qa-action', data: actionData(a, config),
            on: { click: e => {
              if (canSearch() && list.isConnected && list.contains(e.currentTarget)) execute(a);
            } } }, [glyph(a), nameSpan(a), h('kbd', { text: a.keysDisplay || pretty(a.localShortcut) })]);
          // Editing a chord can reuse its ID.
          if (action?.id === a.id && action.label === a.label && action.doubleClickConfirm === a.doubleClickConfirm
            && action.keysDisplay === a.keysDisplay && JSON.stringify(action.keys) === JSON.stringify(a.keys)) next = row;
          group.push(row);
        }
        list.replaceChildren(...exact, ...partial);
        if (!list.childElementCount) list.append(h('p', { text: t('검색 결과가 없습니다') }));
        select(keepSelection ? next : $('button', list)); sync();
      }
      input.addEventListener('input', () => { disarm(); render(); });
      list.addEventListener('focusin', e => { if (e.target.matches('button')) select(e.target); });
      // Prevented keydowns reach the viewer's keyup guard even if closing restores canvas focus.
      list.addEventListener('keydown', e => {
        if (e.key !== 'Enter' || !e.target.matches('button')) return;
        e.preventDefault();
        if (!e.repeat && !e.isComposing && e.keyCode !== 229) e.target.click();
      });
      input.addEventListener('keydown', e => {
        if (e.isComposing || e.keyCode === 229) {
          if (e.key === 'Escape') e.stopPropagation();
          return;
        }
        if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
          e.preventDefault();
          select(e.key === 'ArrowDown' ? current?.nextElementSibling || $('button', list)
            : current?.previousElementSibling || $('button:last-child', list));
        }
        if (e.key === 'Enter') { e.preventDefault(); if (!e.repeat) current?.click(); }
      });
      const edit = button('편집', () => { if (config && canSearch()) { dialog.close(); openEditor(); } }, 'qpal-edit', 'sm ghost');
      const dialog = TD.dialog({ title: t('빠른 액션'), headExtra: [edit], initialFocus: input,
        body: h('div', { class: 'dlg-b' }, [input, list]), onClose: () => {
          palette = null; disarm();
          if (config) dock.inert = config.mode === 'hidden';
          onSearchClose();
        } });
      dialog.el.id = 'qpal';
      palette = { render: () => render(true), close: dialog.close };
      render();
    }

    function openEditor() {
      if (!config || loading || saving || TD.dialogOpen()) return;
      closePop(); closeTop(); disarm();
      const original = config;
      const computer = TD.safeDisplay(peerName() || peer);
      let draft = structuredClone(config), index = 0, busy = false, stale = false;
      let imageJob = 0, reading = false, invalidShortcut = false;
      const controls = h('div', { class: 'qa-controls' });
      const list = h('div', { class: 'qa-list pop-scroll' });
      const form = h('div', { class: 'qa-form pop-scroll' });
      const count = h('span', { class: 'qa-count' });
      const feedback = h('span', { class: 'lead qa-error', attrs: { role: 'alert' } });
      const error = (message, vars) => {
        feedback.textContent = stale ? t('다른 창에서 변경했습니다. 편집기를 다시 여세요') : TD.safeDisplay(t(message, vars));
      };
      const selected = () => draft.actions[index];
      function syncSave() {
        submit.disabled = stale || busy || reading || invalidShortcut;
        cancel.disabled = busy;
        body.inert = busy;
      }
      function select(n) {
        index = Math.max(0, Math.min(n, draft.actions.length - 1));
        imageJob++;
        reading = invalidShortcut = false;
        error(''); syncSave();
        renderForm();
        $('.qa-entry.current', list)?.scrollIntoView({ block: 'nearest' });
        form.scrollTop = 0;
      }
      function move(delta) {
        const items = draft.actions, to = index + delta;
        if (!items[to]) return;
        [items[index], items[to]] = [items[to], items[index]];
        select(to);
        const btn = delta < 0 ? up : down;
        (btn.disabled ? $('.current', list) : btn).focus();
      }
      const add = button('추가', () => {
        if (draft.actions.length >= maxActions) return;
        draft.actions.push({ id: crypto.randomUUID(), label: '', icon: 'folder', ...preset('Win+E'), localShortcut: null, doubleClickConfirm: false });
        select(draft.actions.length - 1);
        $('#qa-name').focus();
      }, 'qa-add', 'sm');
      add.prepend(icon('plus', true));
      const remove = ib('trash', t('삭제'), () => {
        if (!selected()) return;
        draft.actions.splice(index, 1);
        draft.moveWindow.position = Math.min(draft.moveWindow.position, draft.actions.length);
        select(index);
        ($('.current', list) || add).focus();
      }, { id: 'qa-delete', sm: true });
      const reset = button('기본값', () => {
        const back = button('취소', () => prompt.close(), 'qa-reset-cancel', 'dlg');
        const restore = button('기본값 복원', () => {
          prompt.close();
          // Reset only this editor's actions and dock, not client shortcuts.
          const { moveWindow, viewerShortcuts } = original;
          draft = defaults();
          draft.viewerShortcuts = { ...viewerShortcuts };
          draft.moveWindow = { ...moveWindow, position: Math.min(moveWindow.position, draft.actions.length) };
          renderSettings(); select(0);
          $('.current', list).focus();
        }, 'qa-reset-confirm', 'dlg primary');
        const prompt = TD.dialog({ title: t('기본값 복원'), size: 'sm', initialFocus: back,
          body: h('p', { class: 'dlg-b lede', text: t('‘{name}’의 빠른 액션, 아이콘, 단축키와 독 설정을 초기화합니다. 저장할 때 적용됩니다.', { name: computer }) }),
          foot: h('div', { class: 'dlg-f' }, [back, restore]) });
      }, 'qa-reset', 'sm ghost');
      const up = ib('arrow-up', t('위로 이동'), () => move(-1), { id: 'qa-up', sm: true });
      const down = ib('arrow-down', t('아래로 이동'), () => move(1), { id: 'qa-down', sm: true });
      function renderSettings() {
        controls.replaceChildren(...settings(draft, (field, value) => {
          draft[field] = value;
          renderSettings();
          $('[data-field="' + field + '"] [aria-pressed=true]', controls).focus();
        }));
      }
      function renderList() {
        const size = draft.actions.length;
        count.textContent = size + ' / ' + maxActions;
        count.dataset.tip = t('사용자 액션 {n}개', { n: size });
        add.disabled = size >= maxActions;
        add.dataset.tip = add.disabled ? t('사용자 액션은 최대 16개까지 추가할 수 있습니다.') : t('추가');
        up.disabled = index === 0;
        down.disabled = index >= size - 1;
        remove.disabled = !size;
        list.replaceChildren(...draft.actions.map((a, i) => h('button', {
          class: 'qa-entry' + (i === index ? ' current' : ''), type: 'button',
          attrs: { 'aria-pressed': String(i === index), 'data-tip': entryTip(a) }, data: actionData(a, draft),
          on: { click: () => { select(i); $('.current', list).focus(); } },
        }, [
          glyph(a), h('span', { class: 'qa-entry-text' }, [
            h('strong', { class: 'ell', text: displayName(a) || t('새 액션') }),
            h('small', { class: 'ell', text: a.keysDisplay }),
          ]),
        ])));
      }
      list.addEventListener('keydown', e => {
        if (e.ctrlKey || e.metaKey || e.shiftKey) return;
        const focused = $$('.qa-entry', list).indexOf(e.target);
        if (focused < 0) return;
        if (e.key === 'Delete' && !e.altKey) {
          e.preventDefault();
          if (!e.repeat && focused === index) remove.click();
        } else if (e.key === 'ArrowUp' || e.key === 'ArrowDown') {
          e.preventDefault();
          const step = e.key === 'ArrowUp' ? -1 : 1;
          if (e.altKey && focused === index) move(step);
          else select(focused + step);
          $('.current', list).focus();
        }
      });

      function renderForm() {
        const a = selected();
        if (!a) {
          form.replaceChildren(h('p', { class: 'qa-empty', text: t('추가 버튼을 눌러 빠른 액션을 만드세요.') }));
          renderList();
          return;
        }
        const row = (...children) => h('div', { class: 'qa-line' }, children);
        const field = (key, ...children) => h('div', { class: 'qa-field' }, [h('strong', { text: t(key) }), ...children]);
        const preview = h('div', { class: 'qa-preview', attrs: { role: 'group', 'aria-label': t('미리보기') } });
        const previewTitle = h('strong', { class: 'ell' });
        function updatePreview() {
          previewTitle.textContent = TD.safeDisplay(displayName(a) || t('새 액션'));
          const works = a.localShortcut && !sharedCommand(draft, a.localShortcut);
          preview.replaceChildren(h('span', { class: 'qa-preview-icon' }, [glyph(a)]), previewTitle,
            ...(works ? [h('kbd', { text: pretty(a.localShortcut) })] : []));
          preview.dataset.tip = previewTitle.textContent;
        }
        const name = h('input', { id: 'qa-name', type: 'text', class: 'inp', attrs: {
          maxlength: 64, 'aria-label': t('표시 이름'), placeholder: t('새 액션'),
        } });
        name.value = displayName(a);
        name.addEventListener('input', () => {
          a.label = name.value;
          if (!invalidShortcut) error('');
          const entry = $('.qa-entry.current', list);
          $('strong', entry).textContent = TD.safeDisplay(name.value || t('새 액션'));
          entry.dataset.tip = entryTip(a);
          updatePreview();
        });

        const picker = h('div', { class: 'qa-icons', attrs: { role: 'group', 'aria-label': t('아이콘') } },
          icons.map(([key, label]) => ib(key, t(label), () => {
            imageJob++; reading = false;
            syncSave();
            fileButton.disabled = false;
            a.icon = key;
            delete a.iconPng;
            update();
          }, { data: { icon: key } })));
        const file = h('input', { type: 'file', id: 'qa-icon-file', hidden: true,
          attrs: { accept: '.png,.jpg,.jpeg,.webp,.ico', 'aria-label': t('내 아이콘') } });
        const fileButton = button('파일 선택', () => file.click(), 'qa-icon-pick', 'sm');
        fileButton.prepend(icon('folder', true));
        file.addEventListener('change', async () => {
          const chosen = file.files?.[0];
          file.value = '';
          if (!chosen || stale || busy) return;
          const job = ++imageJob;
          reading = fileButton.disabled = true;
          syncSave();
          try {
            const data = await TD.actionIcons.thumbnail(chosen);
            // A delayed decode must not change another entry or a closed draft.
            if (job !== imageJob || stale) return;
            a.iconPng = data;
            update();
          } catch (e) {
            if (job === imageJob) error(e.message);
          } finally {
            if (job === imageJob) {
              reading = fileButton.disabled = false;
              syncSave(); fileButton.focus();
            }
          }
        });
        picker.append(fileButton, file);
        const modButtons = h('div', { class: 'qa-mods' });
        const remote = h('button', { type: 'button', class: 'btn qa-capture', id: 'qa-key', attrs: { 'aria-label': t('원격 키 조합') } });
        const local = h('button', { type: 'button', class: 'btn qa-capture', id: 'qa-shortcut', attrs: { 'aria-label': t('내 PC 단축키') } });
        const functionKey = h('select', { id: 'qa-function', class: 'btn', attrs: { 'aria-label': t('F키 선택') } }, [
          h('option', { text: t('F키'), disabled: true, attrs: { value: '' } }),
          ...functionKeys.map(key => h('option', { text: key, attrs: { value: key } })),
        ]);
        functionKey.addEventListener('change', () => assignShortcut(canonical(functionKey.value)));
        const clear = button('지우기', () => { a.localShortcut = null; validateKey(); }, 'qa-clear', 'ghost');
        const shadowed = h('span', { class: 'note', id: 'qa-shadowed' });
        const recordLabel = () => !a.localShortcut || functionKeys.includes(a.localShortcut)
          ? t('키 입력') : pretty(a.localShortcut);
        const selectedMods = () => a.keys.slice(0, a.keys.length / 2 - 1).map(k => modScan.get(k.scancode));
        function update() {
          if (!invalidShortcut) error('');
          remote.textContent = a.keysDisplay;
          for (const b of modButtons.children) b.setAttribute('aria-pressed', String(selectedMods().includes(b.textContent)));
          local.textContent = recordLabel();
          const owner = sharedCommand(draft, a.localShortcut);
          shadowed.hidden = !owner;
          shadowed.textContent = owner ? t('공통 단축키 ‘{name}’이 우선합니다. 아이콘을 눌러 실행할 수 있습니다.', { name: keyLabel(owner) }) : '';
          functionKey.value = functionKeys.includes(a.localShortcut) ? a.localShortcut : '';
          local.classList.toggle('empty', !a.localShortcut);
          clear.disabled = !a.localShortcut && !invalidShortcut;
          for (const b of $$('.ib', picker)) b.setAttribute('aria-pressed', String(!a.iconPng && b.dataset.icon === a.icon));
          fileButton.setAttribute('aria-pressed', String(!!a.iconPng));
          updatePreview(); renderList();
        }
        function validateKey(message, vars) {
          invalidShortcut = !!message;
          local.setAttribute('aria-invalid', String(invalidShortcut));
          functionKey.setAttribute('aria-invalid', String(invalidShortcut));
          syncSave(); update();
          if (message) error(message, vars);
        }
        function assignShortcut(next) {
          if (!next) { validateKey('지원하지 않는 단축키입니다'); return; }
          const reserved = reservedName(next);
          if (reserved) { validateKey('‘{name}’에서 이미 사용하는 단축키입니다.', { name: reserved }); return; }
          const command = sharedCommand(draft, next);
          if (command) { validateKey('‘{name}’에서 이미 사용하는 단축키입니다.', { name: keyLabel(command) }); return; }
          const conflict = draft.actions.find(other => other !== a && other.localShortcut === next);
          if (conflict) { validateKey('‘{name}’에서 이미 사용하는 단축키입니다.', { name: displayName(conflict) || t('새 액션') }); return; }
          a.localShortcut = next;
          validateKey();
        }
        function setChord(next) {
          const reason = chordError(next.keys);
          if (reason) { error(reason); return; }
          Object.assign(a, next);
          update();
        }
        for (const label of Object.keys(modifiers)) {
          modButtons.append(h('button', { type: 'button', class: 'btn', text: label, on: { click: () => {
            const current = selectedMods();
            const mods = Object.keys(modifiers).filter(k => current.includes(k) !== (k === label));
            const last = a.keys[a.keys.length / 2 - 1];
            const code = Object.keys(scancodes.table).find(c => {
              const k = scancodes.fromCode(c);
              return k.scancode === last.scancode && k.extended === last.extended;
            });
            if (!code) { error('수정키와 일반 키를 함께 선택하세요'); return; }
            setChord(chord(mods, code));
          } } }));
        }
        for (const b of [remote, local]) {
          let capture;
          const stop = () => {
            capture = null;
            b.classList.remove('recording');
            b.textContent = b === remote ? a.keysDisplay : recordLabel();
          };
          b.addEventListener('click', () => {
            b.focus();
            if (b.classList.contains('recording')) { stop(); return; }
            if (b === local) capture = recorder(key => { stop(); assignShortcut(key); });
            b.classList.add('recording');
            b.textContent = t(b === remote ? '조합을 누르세요' : '키를 누르세요');
          });
          b.addEventListener('blur', stop);
          b.addEventListener('keyup', e => capture?.(e));
          b.addEventListener('keydown', e => {
            if (!b.classList.contains('recording')) return;
            e.preventDefault(); e.stopPropagation();
            if (capture) { capture(e); return; }
            if (e.repeat || ['Control', 'Meta', 'Alt', 'Shift'].includes(e.key)) return;
            stop();
            const mods = [e.metaKey && 'Win', e.ctrlKey && 'Ctrl', e.altKey && 'Alt', e.shiftKey && 'Shift'].filter(Boolean);
            if (!mods.length && e.key === 'Escape') return;
            if (!scancodes.fromCode(e.code)) { error('수정키와 일반 키를 함께 선택하세요'); return; }
            setChord(chord(mods.length ? mods : selectedMods(), e.code));
          });
        }
        const chips = h('div', { class: 'qa-presets' }, presets.map(([, , value]) =>
          h('button', { class: 'btn sm', type: 'button', text: value, on: { click: () => setChord(preset(value)) } })));
        const extra = h('div', { id: 'qa-chords', hidden: true }, [modButtons, chips]);
        const presetsButton = button('프리셋', () => {
          extra.hidden = !extra.hidden;
          presetsButton.setAttribute('aria-expanded', String(!extra.hidden));
        }, 'qa-presets', 'sm');
        presetsButton.setAttribute('aria-expanded', 'false');
        presetsButton.setAttribute('aria-controls', 'qa-chords');
        const task = field('원격 키 조합', row(remote, presetsButton));
        const confirm = TD.switchBtn(a.doubleClickConfirm, t('두 번 눌러 실행'), on => {
          a.doubleClickConfirm = on; confirm.setAttribute('aria-checked', String(on));
        }, { id: 'qa-confirm' });
        form.replaceChildren(preview, task);
        form.append(extra);
        form.append(field('표시 이름', name), field('아이콘', h('div', { class: 'qa-icon-select' }, [
          picker, h('span', { class: 'note', text: 'PNG · JPEG · WebP · ICO · 5 MiB' }),
        ])), field('내 PC 단축키', row(local, functionKey, clear)), shadowed);
        form.append(field('두 번 눌러 실행', confirm));
        update();
      }
      const cancel = button('취소', () => dialog.close(), 'qa-cancel', 'dlg');
      const submit = button('저장', async () => {
        if (stale || busy || reading || invalidShortcut) return;
        const invalid = draft.actions.findIndex(a => !text(a.label, 64));
        if (invalid !== -1) { select(invalid); $('#qa-name').focus(); error('이름을 1~64자로 입력하세요'); return; }
        busy = true; syncSave();
        const ok = await save(draft, original);
        busy = false;
        if (ok) dialog.close();
        else if (original !== config) editor.changed();
        else { syncSave(); error('빠른 액션을 저장하지 못했습니다'); }
      }, 'qa-save', 'dlg primary');
      const sidebar = h('div', { class: 'qa-sidebar' }, [h('div', { class: 'qa-line' }, [count, up, down, remove]),
        list, h('div', { class: 'qa-line' }, [add, reset])]);
      const body = h('div', { class: 'qa-body' }, [controls, sidebar, form]);
      const device = h('span', { class: 'qa-device', attrs: { 'data-tip': computer } }, [icon('monitor', true), h('span', { class: 'ell', text: computer })]);
      const dialog = TD.dialog({ title: t('빠른 액션 편집'), size: 'lg', headExtra: [device], body, initialFocus: add,
        foot: h('div', { class: 'dlg-f' }, [feedback, cancel, submit]),
        beforeClose: () => !busy, onClose: () => { imageJob++; editor = null; if (config) dock.inert = config.mode === 'hidden'; leave(); } });
      dialog.el.id = 'qa-ed';
      editor = { changed() {
        if (busy) return;
        stale = true; syncSave(); error('');
      } };
      renderSettings(); select(0);
      ($('.current', list) || add).focus();
    }

    return {
      position, avoidToolbar,
      async connect(peerId) {
        peer = peerId;
        position.connect(peerId);
        await ipc.listen(ipc.EVENTS.quickActionsChanged, e => { if (e?.shared || e?.peerId === peer) load(); });
        await load();
      },
      reload: () => load(), sync, toggle, openPalette, closePalette, moveShortcut,
      holdsModifier: code => heldModifiers.has(modifierCode.get(code)),
      relabel: draw,
      viewerKey: id => pretty((config?.viewerShortcuts || defaultViewer)[id]),
      command(e) {
        const key = shortcutOf(e);
        const keys = config?.viewerShortcuts || defaultViewer;
        return key && viewerCommands.find(id => keys[id] === key);
      },
      shortcuts() {
        if (!config) return null;
        const original = config;
        return {
          bindings: { ...original.viewerShortcuts, move: original.moveWindow.localShortcut },
          actions: new Map(original.actions.filter(a => a.localShortcut).map(a => [a.localShortcut, displayName(a)])),
          current: () => config === original,
          save: ({ move, ...viewerShortcuts }) => save({
            ...original, viewerShortcuts, moveWindow: { ...original.moveWindow, localShortcut: move },
          }, original),
        };
      },
      shortcut(e) {
        const value = shortcutOf(e);
        if (!value) return null;
        if (!config && value === defaultMoveKey) return () => note(loading ? '처리 중…' : '빠른 액션을 불러오지 못했습니다');
        if (!config) return null;
        const shared = sharedCommand(config, value);
        if (shared && shared !== 'move') return null;
        const a = shared === 'move' ? config.moveWindow : config.actions.find(item => item.localShortcut === value);
        return a ? () => execute(a) : null;
      },
    };
  }
  TD.quick = { create, defaults, normalize, fromStored,
    keys: { defaults: () => ({ ...defaultViewer, move: defaultMoveKey }), detachKeys, name: keyLabel, reservedName, modifiersOnly, pretty, shortcutOf, recorder } };
})();

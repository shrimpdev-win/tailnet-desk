/* Per-peer actions. The host receives only an action ID at execution time. */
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
  const icons = [...presets.map(p => p[0]), 'search', 'settings', 'keyboard', 'star'];
  const modifiers = { Win: 'MetaLeft', Ctrl: 'ControlLeft', Alt: 'AltLeft', Shift: 'ShiftLeft' };
  const modScan = new Map([[91, 'Win'], [92, 'Win'], [29, 'Ctrl'], [56, 'Alt'], [42, 'Shift'], [54, 'Shift']]);
  const keyboardName = code => ({ Escape: 'Esc', Delete: 'Del' }[code] || code.replace(/^(Digit|Key)/, ''));
  const pretty = value => value ? value.replace(/\+(Digit|Key)/, '+') : '';
  const displayName = a => presets.some(([id, label]) => a.id === id && a.label === label) ? t(a.label) : a.label;
  const tooltip = a => [displayName(a), a.keysDisplay, pretty(a.localShortcut)].filter(Boolean).join(' · ');
  const text = (s, max) => typeof s === 'string' && s.trim() && [...s].length <= max && !/[\x00-\x1f\x7f-\x9f]/.test(s);
  const exact = (o, fields) => o && Object.keys(o).sort().join(' ') === fields;

  function canonical(raw) {
    if (typeof raw !== 'string') return null;
    const s = raw.replace(/^Ctrl\+Alt\+([1-9])$/, 'Ctrl+Alt+Digit$1');
    return /^(?:Ctrl\+Alt\+Digit[1-9]|Ctrl\+Alt\+Shift\+(?:Key[A-Z]|Digit[5-9])|(?:Ctrl\+Alt(?:\+Shift)?|(?:Ctrl|Alt)\+Shift)\+F(?:[1-9]|1[0-2]))$/.test(s) ? s : null;
  }
  function shortcutOf(e) {
    if (e.metaKey || e.isComposing || e.getModifierState?.('AltGraph')) return null;
    return canonical([e.ctrlKey && 'Ctrl', e.altKey && 'Alt', e.shiftKey && 'Shift', e.code].filter(Boolean).join('+'));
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
    if (!exact(config, 'actions columns mode side') || !['drawer', 'pinned', 'hidden'].includes(config.mode)
      || !['right', 'left'].includes(config.side) || ![1, 2].includes(config.columns)
      || !Array.isArray(config.actions) || config.actions.length > 16) throw Error('빠른 액션을 저장하지 못했습니다');
    const ids = new Set(), assigned = new Set();
    const actions = config.actions.map(a => {
      if (!exact(a, 'doubleClickConfirm icon id keys keysDisplay label localShortcut')
        || !text(a.id, 96) || ids.has(a.id) || !text(a.icon, 64) || !/^[a-zA-Z0-9_-]+$/.test(a.icon)
        || !text(a.keysDisplay, 128) || typeof a.doubleClickConfirm !== 'boolean') throw Error('빠른 액션을 저장하지 못했습니다');
      if (!text(a.label, 64)) throw Error('이름을 1~64자로 입력하세요');
      const error = chordError(a.keys);
      if (error) throw Error(error);
      ids.add(a.id);
      const localShortcut = canonical(a.localShortcut);
      if (a.localShortcut !== null && !localShortcut) throw Error('지원하지 않는 단축키입니다');
      if (localShortcut && assigned.has(localShortcut)) throw Error('이미 사용 중인 단축키입니다');
      assigned.add(localShortcut);
      return { ...a, localShortcut };
    });
    return { ...config, actions };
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
    return { mode: 'drawer', side: 'right', columns: 1, actions: presets.slice(0, 6).map(([id, label, keys], i) =>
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
  const actionIcon = a => icons.includes(a.icon) ? a.icon : 'keyboard';
  const nameSpan = a => h('span', { class: 'ell', text: displayName(a) });

  function create({ blocked, run, focusCanvas, closeTop }) {
    const dock = $('#qa-dock'), rail = $('#rail'), hot = $('#rail-hot'), tab = $('#rail-tab'), pop = $('#rail-pop');
    let peer, config, sequence = 0, loading = false, saving = false, running = false, armed = null, timer, grace;
    let palette, editor, previous = 'drawer';
    const note = (message, tone = 'warn') => TD.toast(t(message), tone, { key: 'actions' });
    const reason = () => blocked() || (loading || saving || running ? '처리 중…' : '');
    function expand(open) {
      clearTimeout(grace);
      if (!config) return;
      const shown = config.mode === 'pinned' || (open && config.mode === 'drawer');
      dock.classList.toggle('open', shown);
      rail.inert = !shown;
      tab.setAttribute('aria-expanded', String(shown));
    }
    function leave() {
      clearTimeout(grace);
      grace = setTimeout(() => {
        if (pop.hidden && !dock.matches(':hover') && !rail.querySelector(':focus-visible')) expand(false);
      }, 180);
    }
    function closePop() {
      pop.hidden = true;
      $('#rail-settings')?.setAttribute('aria-expanded', 'false');
      leave();
    }
    function sync() {
      if (!config) return;
      const why = reason();
      if (blocked()) disarm();
      for (const b of $$('.qa-action')) {
        b.disabled = !!why;
        b.dataset.tip = why ? t(why) : b.dataset.normal;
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
    function draw() {
      if (!config) return;
      const { mode, side, columns, actions } = config;
      const hidden = mode === 'hidden';
      dock.dataset.mode = mode;
      dock.dataset.side = side;
      dock.dataset.columns = columns;
      dock.hidden = rail.hidden = hidden;
      hot.hidden = tab.hidden = mode !== 'drawer';
      const grid = h('div', { class: 'qa-grid pop-scroll' }, actions.map(a => {
        const tip = tooltip(a);
        return ib(actionIcon(a), tip, () => execute(a), { cls: 'qa-action', data: { aid: a.id, normal: tip },
          attrs: { 'data-tip-pos': side === 'right' ? 'left' : 'right' } });
      }));
      grid.hidden = !actions.length;
      rail.replaceChildren(grid, h('div', { class: 'qa-tools' }, [
        ib('edit', t('편집'), openEditor, { id: 'rail-edit', attrs: { 'aria-haspopup': 'dialog' } }),
        ib('settings', t('독 설정'), () => {
          if (!pop.hidden) { closePop(); return; }
          closeTop();
          pop.replaceChildren(...settings(config, (field, value) => {
            if (config[field] !== value) save({ ...config, [field]: value });
          }));
          pop.hidden = false;
          $('#rail-settings').setAttribute('aria-expanded', 'true');
        }, { id: 'rail-settings', attrs: { 'aria-expanded': 'false', 'aria-haspopup': 'dialog', 'aria-controls': 'rail-pop' } }),
      ]));
      pop.hidden = true;
      expand(!hidden && dock.matches(':hover'));
      sync();
      palette?.render();
    }
    function adopt(next) {
      // A matching snapshot must keep the action references held by the existing buttons.
      if (JSON.stringify(next) === JSON.stringify(config)) { sync(); return; }
      config = next;
      disarm(); draw(); editor?.changed();
    }
    async function load() {
      const seq = ++sequence;
      loading = true;
      sync();
      try {
        const next = normalize(await ipc.getQuickActions(peer));
        if (seq !== sequence) return;
        loading = false;
        adopt(next);
      } catch {
        if (seq !== sequence) return;
        loading = false;
        clearTimeout(grace);
        disarm();
        config = null;
        dock.hidden = true;
        palette?.close();
        editor?.changed();
        note('빠른 액션을 불러오지 못했습니다', 'err');
      }
    }
    async function save(next) {
      if (loading || saving || !config) return false;
      let checked;
      try { checked = normalize(next); }
      catch (e) { note(e.message); return false; }
      saving = true;
      const seq = sequence;
      sync();
      try {
        const saved = await ipc.saveQuickActions(peer, checked);
        if (seq === sequence) adopt(saved);
        return true;
      } catch {
        note('빠른 액션을 저장하지 못했습니다', 'err');
        await load();
        return false;
      } finally { saving = false; sync(); }
    }
    async function execute(a) {
      if (!config?.actions.includes(a) || reason()) return;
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
      } catch {
        note('빠른 액션을 실행하지 못했습니다', 'err');
        await load();
      } finally { running = false; sync(); }
    }
    async function toggle() {
      if (!config) { await load(); if (!config) return; }
      if (config.mode !== 'hidden') previous = config.mode;
      const mode = config.mode === 'hidden' ? previous : 'hidden';
      if (await save({ ...config, mode })) {
        focusCanvas();
        if (mode === 'drawer') { expand(true); leave(); }
      }
    }
    hot.addEventListener('pointerenter', () => expand(true));
    tab.addEventListener('pointerenter', () => expand(true));
    tab.addEventListener('click', () => { expand(true); $('#rail button:enabled')?.focus(); });
    dock.addEventListener('pointerenter', () => expand(true));
    dock.addEventListener('pointerleave', leave);
    dock.addEventListener('focusout', leave);
    dock.addEventListener('keydown', e => {
      if (e.key === 'Escape') {
        e.preventDefault(); e.stopPropagation();
        if (!pop.hidden) { closePop(); $('#rail-settings').focus(); }
        else { focusCanvas(); expand(false); }
      }
    });
    document.addEventListener('pointerdown', e => {
      if (!pop.hidden && !pop.contains(e.target) && !$('#rail-settings')?.contains(e.target)) closePop();
      if (!dock.contains(e.target) && !e.target.closest('#qpal')) disarm();
    });
    window.addEventListener('blur', disarm);
    async function openPalette() {
      if (!config && !loading && peer) await load();
      if (!config || TD.dialogOpen()) return;
      closePop(); closeTop(); disarm();
      const input = h('input', { class: 'inp', type: 'search', attrs: { placeholder: t('빠른 액션 검색'), 'aria-label': t('빠른 액션 검색') } });
      const list = h('div', { class: 'qa-results pop-scroll' });
      let index = 0;
      function select(i) {
        const items = $$('button', list);
        index = items.length ? (i + items.length) % items.length : 0;
        items.forEach((b, n) => b.classList.toggle('current', n === index));
        items[index]?.scrollIntoView({ block: 'nearest' });
      }
      function render() {
        const query = input.value.trim().toLowerCase();
        const matches = config.actions.filter(a => tooltip(a).toLowerCase().includes(query));
        list.replaceChildren(...matches.map(a => h('button', { type: 'button', class: 'qa-action', data: { aid: a.id, normal: tooltip(a) },
          on: { click: () => execute(a) } }, [icon(actionIcon(a)), nameSpan(a), h('kbd', { text: a.keysDisplay })])));
        if (!matches.length) list.append(h('p', { text: t('검색 결과가 없습니다') }));
        select(0); sync();
      }
      input.addEventListener('input', () => { disarm(); render(); });
      input.addEventListener('keydown', e => {
        if (e.isComposing) return;
        if (e.key === 'ArrowDown' || e.key === 'ArrowUp') { e.preventDefault(); select(index + (e.key === 'ArrowDown' ? 1 : -1)); }
        if (e.key === 'Enter') { e.preventDefault(); if (!e.repeat) $$('button', list)[index]?.click(); }
      });
      const edit = button('편집', () => { palette.close(); openEditor(); }, 'qpal-edit', 'sm ghost');
      const dialog = TD.dialog({ title: t('빠른 액션'), headExtra: [edit], initialFocus: input,
        body: h('div', { class: 'dlg-b' }, [input, list]), onClose: () => { palette = null; disarm(); } });
      dialog.el.id = 'qpal';
      palette = { render, close: dialog.close };
      render();
    }

    function openEditor() {
      if (!config || TD.dialogOpen()) return;
      closePop(); closeTop(); disarm();
      const original = config;
      let draft = structuredClone(config), index = 0, busy = false, stale = false;
      const controls = h('div', { class: 'qa-controls' });
      const list = h('div', { class: 'qa-list pop-scroll' });
      const form = h('div', { class: 'qa-form pop-scroll' });
      const count = h('span', { class: 'qa-count' });
      const feedback = h('span', { class: 'lead qa-error', attrs: { role: 'alert' } });
      const error = message => { feedback.textContent = message ? t(message) : ''; };
      function select(n) {
        index = Math.max(0, n);
        if (!stale) error('');
        renderList(); renderForm();
        $('.qa-entry.current', list)?.scrollIntoView({ block: 'nearest' });
      }
      function move(delta) {
        const to = index + delta;
        if (!draft.actions[to]) return;
        const [a] = draft.actions.splice(index, 1);
        draft.actions.splice(to, 0, a);
        select(to);
        $('#qa-' + (delta < 0 ? 'up' : 'down'))?.focus();
      }
      const add = button('추가', () => {
        if (draft.actions.length >= 16) return;
        draft.actions.push({ id: crypto.randomUUID(), label: '', icon: 'folder', ...preset('Win+E'), localShortcut: null, doubleClickConfirm: false });
        select(draft.actions.length - 1);
        $('#qa-name').focus();
      }, 'qa-add', 'sm');
      add.prepend(icon('plus', true));
      const reset = button('기본값', () => { draft = defaults(); renderSettings(); select(0); }, 'qa-reset', 'sm ghost');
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
        count.textContent = size + ' / 16';
        add.disabled = size >= 16;
        up.disabled = index === 0;
        down.disabled = index >= size - 1;
        list.replaceChildren(...draft.actions.map((a, i) => {
          const entry = h('button', { class: 'qa-entry' + (i === index ? ' current' : ''), type: 'button',
            attrs: { 'aria-pressed': String(i === index), 'data-tip': tooltip(a) },
            on: { click: () => { select(i); $('.current', list)?.focus(); } } }, [
            icon(actionIcon(a)), h('span', { class: 'qa-entry-text' }, [
              h('strong', { class: 'ell', text: displayName(a) || t('새 액션') }), h('small', { class: 'ell', text: a.keysDisplay }),
            ]),
          ]);
          return entry;
        }));
      }
      function renderForm() {
        const a = draft.actions[index];
        if (!a) { form.replaceChildren(h('p', { text: t('새 액션을 추가하세요') })); return; }
        const name = h('input', { id: 'qa-name', type: 'text', class: 'inp', attrs: { maxlength: 64, 'aria-label': t('이름'), placeholder: t('새 액션') } });
        name.value = displayName(a);
        name.addEventListener('input', () => {
          a.label = name.value;
          if (!stale) error('');
          const entry = $('.qa-entry.current', list);
          $('strong', entry).textContent = name.value || t('새 액션');
          entry.dataset.tip = tooltip(a);
        });
        const picker = h('div', { class: 'qa-icons', attrs: { role: 'group', 'aria-label': t('아이콘') } },
          icons.map((key, i) => ib(key, t(presets[i]?.[1] || ['검색', '설정', '키보드', '별'][i - presets.length]), () => {
            a.icon = key;
            $$('.ib', picker).forEach((b, n) => b.setAttribute('aria-pressed', String(icons[n] === key)));
            renderList();
          }, { data: { icon: key }, pressed: key === a.icon })));
        const modButtons = h('div', { class: 'qa-mods' });
        const remote = h('button', { type: 'button', class: 'btn qa-capture', id: 'qa-key', attrs: { 'aria-label': t('원격 키 조합') } });
        const local = h('button', { type: 'button', class: 'btn qa-capture', id: 'qa-shortcut', attrs: { 'aria-label': t('단축키') } });
        const clear = button('지우기', () => { a.localShortcut = null; update(); }, 'qa-clear', 'ghost');
        const selectedMods = () => a.keys.slice(0, a.keys.length / 2 - 1).map(k => modScan.get(k.scancode));
        function update() {
          if (!stale) error('');
          remote.textContent = a.keysDisplay;
          local.textContent = pretty(a.localShortcut) || t('클릭 후 조합 입력');
          local.classList.toggle('empty', !a.localShortcut);
          clear.disabled = !a.localShortcut;
          for (const b of modButtons.children) b.setAttribute('aria-pressed', String(selectedMods().includes(b.textContent)));
          renderList();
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
          const stop = () => {
            b.classList.remove('recording');
            b.textContent = b === remote ? a.keysDisplay : pretty(a.localShortcut) || t('클릭 후 조합 입력');
          };
          b.addEventListener('click', () => {
            b.focus();
            b.classList.add('recording');
            b.textContent = t('조합을 누르세요');
          });
          b.addEventListener('blur', stop);
          b.addEventListener('keydown', e => {
            if (!b.classList.contains('recording')) return;
            e.preventDefault(); e.stopPropagation();
            if (e.repeat || ['Control', 'Meta', 'Alt', 'Shift'].includes(e.key)) return;
            stop();
            const mods = [e.metaKey && 'Win', e.ctrlKey && 'Ctrl', e.altKey && 'Alt', e.shiftKey && 'Shift'].filter(Boolean);
            if (!mods.length && e.key === 'Escape') return;
            if (b === remote) {
              if (!scancodes.fromCode(e.code)) { error('수정키와 일반 키를 함께 선택하세요'); return; }
              setChord(chord(mods.length ? mods : selectedMods(), e.code));
            } else {
              const next = shortcutOf(e);
              if (!next) { error('지원하지 않는 단축키입니다'); return; }
              if (draft.actions.some(other => other !== a && canonical(other.localShortcut) === next)) { error('이미 사용 중인 단축키입니다'); return; }
              a.localShortcut = next;
              update();
            }
          });
        }
        const chips = h('div', { class: 'qa-presets' }, presets.map(([, , value]) =>
          h('button', { class: 'btn sm', type: 'button', text: value, on: { click: () => setChord(preset(value)) } })));
        const confirm = TD.switchBtn(a.doubleClickConfirm, t('두 번 눌러 실행'), on => {
          a.doubleClickConfirm = on; confirm.setAttribute('aria-checked', String(on));
        }, { id: 'qa-confirm' });
        const remove = button('삭제', () => { draft.actions.splice(index, 1); select(Math.min(index, draft.actions.length - 1)); }, 'qa-delete', 'sm danger');
        remove.prepend(icon('trash', true));
        const row = (...children) => h('div', { class: 'qa-line' }, children);
        const field = (key, ...children) => h('div', { class: 'qa-field' }, [h('strong', { text: t(key) }), ...children]);
        form.replaceChildren(field('이름', name), field('아이콘', picker), field('원격 키 조합', row(modButtons, remote), chips),
          field('단축키', row(local, clear)), row(h('strong', { text: t('두 번 눌러 실행') }), confirm, remove));
        update();
      }
      const cancel = button('취소', () => dialog.close(), 'qa-cancel', 'dlg');
      const submit = button('저장', async () => {
        if (stale || busy) return;
        const invalid = draft.actions.findIndex(a => !text(a.label, 64));
        if (invalid !== -1) { select(invalid); $('#qa-name').focus(); error('이름을 1~64자로 입력하세요'); return; }
        busy = true; submit.disabled = true;
        const ok = await save(draft);
        busy = false;
        if (ok) dialog.close();
        else if (original !== config) editor.changed();
        else { submit.disabled = stale; error('빠른 액션을 저장하지 못했습니다'); }
      }, 'qa-save', 'dlg primary');
      const sidebar = h('div', { class: 'qa-sidebar' }, [h('div', { class: 'qa-line' }, [count, up, down]),
        list, h('div', { class: 'qa-line' }, [add, reset])]);
      const body = h('div', { class: 'qa-body' }, [controls, sidebar, form]);
      const dialog = TD.dialog({ title: t('빠른 액션 편집'), size: 'lg', body, initialFocus: add,
        foot: h('div', { class: 'dlg-f' }, [feedback, cancel, submit]),
        beforeClose: () => !busy, onClose: () => { editor = null; leave(); } });
      dialog.el.id = 'qa-ed';
      editor = { changed() {
        if (busy) return;
        stale = true; submit.disabled = true;
        error('다른 창에서 변경했습니다. 편집기를 다시 여세요');
      } };
      renderSettings(); select(0);
      $('#qa-name')?.focus();
    }

    return {
      async connect(peerId) {
        peer = peerId;
        await ipc.listen(ipc.EVENTS.quickActionsChanged, e => { if (e?.peerId === peer) load(); });
        await load();
      },
      reload: load, sync, toggle, openPalette,
      relabel: draw,
      shortcut(e) {
        const value = shortcutOf(e);
        const a = value && config?.actions.find(item => item.localShortcut === value);
        return a ? () => execute(a) : null;
      },
    };
  }
  TD.quick = { create, defaults, normalize };
})();

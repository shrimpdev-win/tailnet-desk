/* Client-wide draft. Recorder input is consumed before viewer shortcuts. */
(() => {
  'use strict';
  const TD = window.TD;
  const { h, ib, t, icon } = TD;
  const { keys } = TD.quick;
  const monitors = ['monitor1', 'monitor2', 'monitor3', 'monitor4'];
  const conflict = name => t('‘{name}’에서 이미 사용하는 단축키입니다.', { name });
  const defaults = keys.defaults();
  const differs = (a, b) => Object.keys(defaults).some(id => a[id] !== b[id]);
  const button = (text, id, cls, click) => h('button', { class: 'btn sm ' + cls, type: 'button', id, text: t(text), on: { click } });

  function create({ host, quick, close }) {
    let current;
    function open() {
      if (current?.busy) return;
      const dirty = current && differs(current.draft, current.original.bindings);
      const original = dirty ? current.original : quick.shortcuts();
      const expanded = host.querySelector('details')?.open && current;
      const title = h('div', { class: 'pp-h' }, [
        h('strong', { text: t('단축키 편집') }),
        ib('close', t('닫기'), close),
      ]);
      if (!original) {
        current = null;
        host.replaceChildren(title, h('p', { class: 'sk-note', text: t('단축키를 불러오지 못했습니다') }),
          button('단축키 다시 불러오기', 'sk-reload', '', () => quick.reload()));
        return;
      }
      const draft = { ...(dirty ? current.draft : original.bindings) };
      const edit = current = { draft, original, busy: false, recording: null };
      const rows = new Map();
      const note = h('div', { class: 'sk-note', id: 'sk-note', attrs: { role: 'status' } });
      const summary = h('span', { class: 'sk-summary' });
      const reset = button('기본값 복원', 'sk-reset', 'ghost', () => {
        Object.assign(draft, defaults);
        refresh();
      });
      const cancel = button('취소', 'sk-cancel', 'ghost', close);
      const reload = button('단축키 다시 불러오기', 'sk-reload', '', () => { current = null; open(); });
      const submit = button('저장', 'sk-save', 'primary', async () => {
        if (edit.busy || current !== edit || !original.current()) return;
        edit.busy = true;
        refresh();
        const saved = await original.save(draft);
        if (current !== edit) return;
        edit.busy = false;
        if (saved) close();
        else refresh(t('단축키를 저장하지 못했습니다'));
      });
      function row(id) {
        const label = keys.name(id);
        const value = h('kbd');
        const control = h('button', { type: 'button', class: 'sk-row', data: { shortcut: id },
          attrs: { 'aria-describedby': 'sk-note' }, on: {
            click() {
              control.focus({ preventScroll: true });
              edit.recording = edit.recording === id ? null : id;
              edit.capture = keys.recorder(key => assign(id, key));
              refresh();
            },
            keyup(e) { if (edit.recording === id) edit.capture(e); },
            blur() {
              if (edit.recording !== id) return;
              edit.recording = null;
              refresh();
            },
          } }, [h('span', { text: label }), value]);
        const clear = ib('close', t('{name} 단축키 지우기', { name: label }), () => {
          draft[id] = null;
          edit.recording = null;
          refresh();
          control.focus({ preventScroll: true });
        }, { cls: 'sk-clear', sm: true, data: { clearShortcut: id } });
        rows.set(id, { label, value, control, clear });
        return h('div', { class: 'sk-entry' }, [control, clear]);
      }
      const details = h('details', { class: 'sk-monitors' }, [
        h('summary', { class: 'sk-row' }, [h('span', { text: t('모니터 선택') }), summary]),
        ...monitors.map(row),
      ]);
      details.open = !!expanded;
      const detach = h('select', { id: 'sk-detach', attrs: { 'aria-label': keys.name('detach') },
        on: { change() { draft.detach = detach.value; refresh(); } } },
      keys.detachKeys.map(key => h('option', { attrs: { value: key }, text: t('{key}+드래그', { key }) })));
      const list = h('div', { class: 'sk-list pop-scroll' }, [
        row('toolbar'), row('cycle'), row('move'), details, row('dock'), row('search'), row('disconnect'),
        h('label', { class: 'sk-row' }, [h('span', { text: keys.name('detach') }), detach]),
      ]);
      function refresh(error, notice) {
        if (edit !== current) return;
        const stale = !edit.busy && !original.current();
        const active = edit.recording;
        const message = stale ? t('다른 창에서 단축키를 변경했습니다. 다시 불러오세요.') : error;
        note.textContent = TD.safeDisplay(message || notice || t(active ? '키나 조합을 누르세요. 같은 항목을 다시 누르면 입력이 취소됩니다.'
          : '모든 원격 PC에 같은 단축키가 적용됩니다.'));
        note.classList.toggle('error', !!message);
        list.inert = stale || edit.busy;
        cancel.disabled = edit.busy;
        reload.hidden = !stale;
        reset.hidden = submit.hidden = stale;
        reset.disabled = edit.busy || !differs(draft, defaults);
        submit.disabled = edit.busy || !!active || !differs(draft, original.bindings);
        detach.value = draft.detach;
        summary.textContent = monitors.every(id => draft[id] === defaults[id]) ? 'Ctrl+Alt+Shift+1–4' : t('개별 설정');
        for (const [id, { control, label, value, clear }] of rows) {
          const recording = active === id;
          const display = recording ? t('키를 누르세요') : keys.pretty(draft[id]) || t('지정 안 함');
          value.textContent = display;
          control.setAttribute('aria-pressed', String(recording));
          control.setAttribute('aria-label', t('{name} 단축키 변경', { name: label }) + ' · ' + display);
          control.classList.toggle('changed', draft[id] !== original.bindings[id]);
          control.classList.toggle('empty', !draft[id]);
          clear.disabled = !draft[id];
        }
      }
      function assign(id, key) {
        if (!key) { refresh(t('키를 인식하지 못했습니다. 다시 눌러 주세요.')); return; }
        if (id === 'disconnect' && keys.modifiersOnly(key)) { refresh(t('연결 끊기는 Ctrl · Alt · Shift · Win만으로 지정할 수 없습니다. 다른 키와 함께 누르세요.')); return; }
        const reserved = keys.reservedName(key);
        if (reserved) { refresh(conflict(reserved)); return; }
        const other = Object.keys(draft).find(k => k !== 'detach' && k !== id && draft[k] === key);
        if (other) { refresh(conflict(keys.name(other))); return; }
        draft[id] = key;
        edit.recording = null;
        const action = original.actions.get(key);
        refresh(null, action && t('‘{name}’보다 이 단축키가 우선합니다. 빠른 액션은 아이콘으로 실행할 수 있습니다.', { name: action }));
      }
      edit.record = e => {
        if (!edit.recording) return false;
        edit.capture(e);
        return true;
      };
      reset.prepend(icon('retry', true));
      host.replaceChildren(title, list, note, h('div', { class: 'sk-footer' }, [reset, reload, cancel, submit]));
      refresh();
    }
    return { open, closed: () => { current = null; }, record: e => current?.record(e) };
  }
  TD.shortcuts = { create };
})();

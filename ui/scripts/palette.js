/* Ctrl+K 빠른 검색 (타이틀바 아래 글래스 시트) — PC와 명령을 한 곳에서. ↑↓ 이동 · Enter 실행 · Shift+Enter 보기 전용. */
(function () {
  'use strict';
  const TD = window.TD;
  const h = TD.h;
  const t = TD.t;
  let openState = null;

  function open(source) {
    if (openState) return;
    const input = h('input', { type: 'text', attrs: { placeholder: t('PC 이름 · IP · 명령'), 'aria-label': t('빠른 검색'), autocomplete: 'off', role: 'combobox', 'aria-expanded': 'true', 'aria-controls': 'pal-list', 'data-autofocus': '' } });
    const list = h('ul', { class: 'pal-list', id: 'pal-list', attrs: { role: 'listbox', 'aria-label': t('결과') } });
    let flat = [], sel = 0;
    function render() {
      const groups = source(input.value);
      flat = [];
      const nodes = [];
      for (const g of groups) {
        if (!g.items.length) continue;
        nodes.push(h('li', { class: 'pal-grp', text: g.name, attrs: { role: 'presentation' } }));
        const shown = g.limit ? g.items.slice(0, g.limit) : g.items;
        for (const it of shown) {
          const idx = flat.length;
          flat.push(it);
          nodes.push(h('li', { class: 'pal-it', id: 'pal-' + idx, attrs: { role: 'option', 'aria-selected': 'false' }, on: { mousemove: () => select(idx), click: (e) => run(idx, e.shiftKey) } }, [
            it.icon ? TD.icon(it.icon, true) : h('span', { class: 'dot ' + (it.dot || ''), attrs: { 'aria-hidden': 'true' } }), // 명령은 아이콘, PC 는 상태 점
            h('span', { class: 'pal-t' }, [h('strong', { class: 'ell', text: it.label }), h('small', { class: 'ell', text: it.sub || '' })]),
            it.badge || h('span'),
          ]));
        }
        if (g.limit && g.items.length > g.limit) nodes.push(h('li', { class: 'pal-more', text: t('외 {n}대 · 검색어를 더 입력하세요', { n: g.items.length - g.limit }), attrs: { role: 'presentation' } }));
      }
      if (!flat.length) nodes.push(h('li', { class: 'pal-more', text: t('결과 없음'), attrs: { role: 'presentation' } }));
      list.replaceChildren(...nodes);
      select(Math.min(sel, Math.max(0, flat.length - 1)));
    }
    function select(i) {
      sel = i;
      list.querySelectorAll('.pal-it').forEach((el) => el.setAttribute('aria-selected', String(el.id === 'pal-' + i)));
      const el = list.querySelector('#pal-' + i);
      if (el) { el.scrollIntoView({ block: 'nearest' }); input.setAttribute('aria-activedescendant', el.id); }
    }
    function run(i, shift) {
      const it = flat[i];
      if (!it) return;
      d.close('run');
      setTimeout(() => it.run(!!shift), 0);
    }
    input.addEventListener('input', () => { sel = 0; render(); });
    input.addEventListener('keydown', (e) => {
      if (e.isComposing || e.keyCode === 229) return;
      if (e.key === 'ArrowDown') { e.preventDefault(); select((sel + 1) % Math.max(1, flat.length)); }
      else if (e.key === 'ArrowUp') { e.preventDefault(); select((sel - 1 + flat.length) % Math.max(1, flat.length)); }
      else if (e.key === 'Enter') { e.preventDefault(); run(sel, e.shiftKey); }
    });
    const d = TD.dialog({
      class: 'palette', title: t('빠른 검색'), noClose: true,
      body: h('div', { class: 'pal-body' }, [h('div', { class: 'pal-in' }, [TD.icon('search'), input]), list]),
      foot: h('div', { class: 'pal-foot' }, [h('span', {}, [h('kbd', { text: '↑↓' }), ' ' + t('이동')]), h('span', {}, [h('kbd', { text: 'Enter' }), ' ' + t('연결')]), h('span', {}, [h('kbd', { text: 'Shift+Enter' }), ' ' + t('보기 전용')]), h('span', {}, [h('kbd', { text: 'Esc' }), ' ' + t('닫기')])]),
      initialFocus: input,
      onClose: () => { openState = null; },
    });
    d.el.parentElement.classList.add('pal-back');
    openState = d;
    render();
  }

  TD.palette = { open };
})();

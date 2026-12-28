/* Launcher help. The viewer edits its per-peer shortcuts directly. */
(function () {
  'use strict';
  const TD = window.TD;
  const { h } = TD;
  const t = TD.t;
  const CONNECT = [
    ['download', '두 PC에 설치', '두 PC에 Tailscale과 TailnetDesk를 설치하고 같은 테일넷에 로그인합니다.'],
    ['connect', 'PC 고르기', '상대 PC에서 원격 허용을 켠 뒤, 목록에서 그 PC의 연결 버튼을 누릅니다.'],
    ['check', '허용 받기', '상대 PC에서 허용을 누르거나, 그 PC에 설정된 무인 PIN을 입력하면 연결됩니다.'],
  ];
  const RECEIVE = [
    ['shield', '원격 허용 켜기', '설정 › 원격 수신 보안에서 원격 허용을 켭니다.'],
    ['check', '요청 확인하기', '연결 요청 창이 뜨면 상대 PC의 이름을 확인하고 허용을 누릅니다.'],
    ['key', '자리에 없을 때', '같은 설정에서 무인 PIN이나 OTP를 등록하면 허용을 누르지 않아도 연결할 수 있습니다.'],
  ];
  const STATUS = [
    ['dot ok', '온라인 · 직접', '두 PC가 직접 연결됩니다. 반응이 가장 빠릅니다.'],
    ['dot vio', '온라인 · 중계', 'Tailscale 중계 서버를 거쳐 연결됩니다. 반응이 느릴 수 있습니다.'],
    ['dot', '오프라인', '테일넷에 보이지 않는 PC는 연결할 수 없습니다.'],
    ['key', '무인', '상대 PC에 무인 PIN이 설정되어 승인 없이 바로 연결할 수 있습니다.'],
    ['lock', '화면 잠김', '상대 PC가 잠금 · 로그인 화면입니다. Ctrl+Alt+Del은 뷰어 툴바에서 보냅니다.'],
    ['connect-off', '연결 잠금', '내 PC에서 실수로 연결하지 않게 막습니다'],
    ['input-off', '보기 전용으로 제한', '이 표시가 있는 PC가 내 PC에 연결하면 화면만 볼 수 있습니다.'],
  ];
  const MODES = [
    ['connect', '승인 요청 (기본)', '상대 PC 앞 사용자가 30초 안에 허용하면 연결됩니다. 허용은 이번 1회만 적용됩니다.'],
    ['key', '무인 PIN', '상대 PC에 설정된 숫자 6~12자리 PIN으로 바로 연결합니다. 5회 틀리면 잠깁니다.'],
    ['eye', '보기 전용', '화면만 보고 키보드 · 마우스 입력은 보내지 않습니다.'],
  ];
  const LAUNCHER_KEYS = [
    ['Ctrl+K', '검색 팔레트 (PC · 명령)'],
    ['/', 'PC 검색으로 이동'],
    ['더블클릭', 'PC 행 바로 연결'],
    ['Esc', '연결 대기 취소 · 창 닫기'],
    ['Ctrl+,', '설정'],
    ['F1', '도움말'],
  ];
  const HOST = [
    ['shield', '연결 받기', '원격 허용을 켜면 Tailscale 주소(100.64.0.0/10)에서만 수신합니다. LAN · 인터넷에는 열리지 않습니다.'],
    ['sliders', '태그 제한 설정', '설정 › 기기 관리에서 태그를 하나씩 추가하고 켜거나 끄세요. 켜진 허용 태그가 있으면 하나 이상 일치하는 PC만 표시하고 연결합니다. 켜진 차단 태그가 우선하며 꺼진 태그는 적용하지 않습니다. 기존 수신 차단과 인증은 그대로입니다.'],
    ['check', '지문 확인', '처음 연결한 PC의 인증서 지문을 저장해 두고, 바뀌면 연결 전에 알려 줍니다.'],
    ['monitor', '가상 모니터 (VDD)', '모니터가 없는 PC는 Virtual Display Driver를 설치하면 원격 화면을 쓸 수 있습니다.'],
    ['settings', '시스템 서비스', '설정 › 원격 수신 보안에서 UAC 보안 화면 원격 제어를 켜거나 끌 수 있습니다.'],
  ];

  const tk = (k) => (/^[A-Za-z0-9+~,/ ]+$/.test(k) ? k : t(k)); // 키 이름은 그대로, '더블클릭' 같은 말만 번역
  const row = ([ic, title, text]) => h('div', { class: 'guide-row' }, [
    ic.startsWith('dot') ? h('span', { class: ic, attrs: { 'aria-hidden': 'true' } }) : TD.icon(ic),
    h('div', {}, [h('strong', { text: t(title) }), h('span', { text: t(text) })]),
  ]);
  const keys = (list) => h('div', { class: 'keys' }, list.flatMap(([k, d]) => [h('kbd', { text: k ? tk(k) : '' }), h('span', { text: t(d) })]));
  const sec = (title, kids) => h('section', { class: 'guide-sec', attrs: { 'aria-label': t(title) } }, [h('h3', { text: t(title) })].concat(kids));

  function launcherSections() {
    return [
      sec('다른 PC에 연결하기', CONNECT.map(row)),
      sec('내 PC에서 연결 받기', RECEIVE.map(row)),
      sec('상태 아이콘', STATUS.map(row)),
      sec('연결 방식', MODES.map(row)),
      sec('단축키', [keys(LAUNCHER_KEYS)]),
      sec('원격 수신 보안 · VDD', HOST.map(row)),
    ];
  }
  /* 검색 칸 + 항목들. 제목이 맞으면 그 항목 전체, 아니면 맞는 줄만 보임 */
  function guideBody(query = '') {
    const sections = launcherSections();
    const none = h('p', { class: 'guide-none', text: t('검색 결과 없음'), attrs: { role: 'status' } });
    const find = () => {
      const q = input.value.trim().toLowerCase(), has = (el) => el.textContent.toLowerCase().includes(q);
      for (const section of sections) {
        const whole = has(section.firstElementChild);
        const lines = [...section.querySelectorAll('.guide-row')].map((el) => [el]);
        for (const kbd of section.querySelectorAll('kbd')) lines.push([kbd, kbd.nextElementSibling]);
        for (const line of lines) { const hide = !whole && !line.some(has); for (const el of line) el.hidden = hide; }
        section.hidden = lines.every(([el]) => el.hidden);
      }
      none.hidden = sections.some((section) => !section.hidden);
    };
    const input = h('input', { type: 'search', class: 'field', id: 'guide-search', on: { input: find },
      attrs: { placeholder: t('도움말 검색'), 'aria-label': t('도움말 검색'), autocomplete: 'off', spellcheck: 'false' } });
    input.value = query;
    find();
    return [input, none, ...sections];
  }
  /* 런처: 오른쪽 360px 글래스 시트 (Esc · ×) */
  let sheet = null;
  function openSheet() {
    if (sheet) { sheet.close('toggle'); return; }
    if (TD.dialogOpen()) return;
    sheet = TD.dialog({
      class: 'guide-sheet', size: 'side', title: t('도움말'), closeLabel: t('도움말 닫기'),
      body: h('div', { class: 'dlg-b guide-body' }, guideBody()),
      onClose: () => { sheet = null; },
    });
    sheet.back.classList.add('guide-back');
  }
  // 언어를 바꾸면 열린 시트를 다시 그림
  TD.i18n.onChange(() => {
    if (!sheet) return;
    sheet.titleEl.textContent = t('도움말');
    const x = sheet.el.querySelector('.dlg-x'); if (x) { x.setAttribute('aria-label', t('도움말 닫기')); x.dataset.tip = t('닫기 · Esc'); }
    const b = sheet.el.querySelector('.guide-body');
    if (!b) return;
    const focused = b.contains(document.activeElement);
    b.replaceChildren(...guideBody(b.querySelector('#guide-search').value));
    if (focused) b.querySelector('#guide-search').focus({ preventScroll: true });
  });

  TD.guide = { openSheet };
})();

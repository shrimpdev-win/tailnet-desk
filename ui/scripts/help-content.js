/* 도움말 본문 — 런처 도움말 시트(F1)와 뷰어 툴바 도움말 팝오버가 같은 문구를 씁니다. 원 모양 ? 버튼 0개.
 * v0.3: 문구는 한국어 원문으로 두고 그릴 때 TD.t 로 번역합니다(언어를 바꾸면 다시 그림). */
(function () {
  'use strict';
  const TD = window.TD;
  const { h } = TD;
  const t = TD.t;
  const STATUS = [
    ['dot ok', '온라인 · Direct', 'P2P 직접 경로. 지연이 가장 낮습니다.'],
    ['dot vio', '온라인 · DERP', 'Tailscale 중계 경로. 연결은 되지만 지연이 큽니다.'],
    ['dot', '오프라인', '테일넷에 보이지 않는 PC는 연결할 수 없습니다.'],
    ['key', '무인', '상대 PC에 무인 PIN이 설정되어 승인 없이 바로 연결할 수 있습니다.'],
    ['lock', '잠금', '상대 PC가 잠금 · 로그인 화면입니다. Ctrl+Alt+Del은 뷰어 툴바에서 보냅니다.'],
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
    ['Esc', '연결 대기 취소 · 시트 닫기'],
    ['Ctrl+,', '설정'],
    ['F1', '도움말'],
  ];
  const VIEWER_KEYS = [
    ['Ctrl+Alt+Home', '툴바 열기 · 닫기'],
    ['Ctrl+Alt+M', '모니터 순환'],
    ['Ctrl+Alt+Shift+1~4', '모니터 선택'],
    ['Ctrl+Alt+Q', '독 표시 전환'],
    ['Ctrl+Alt+Space', '빠른 액션 검색 및 편집'],
    ['Alt+드래그', '붙은 창 분리'],
  ];
  const HOST = [
    ['shield', '연결 받기', '원격 허용을 켜면 Tailscale 주소(100.64.0.0/10)에서만 수신합니다. LAN · 인터넷에는 열리지 않습니다.'],
    ['lock', '지문 확인', '처음 연결한 PC의 인증서 지문을 저장해 두고, 바뀌면 연결 전에 알려 줍니다.'],
    ['monitor', '가상 모니터 (VDD)', '모니터가 없는 PC는 Virtual Display Driver를 설치하면 원격 화면을 쓸 수 있습니다.'],
    ['settings', '시스템 서비스', '설정 › 시스템 · VDD에서 UAC 보안 화면 제어 상태를 확인하세요.'],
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
      sec('상태 아이콘', STATUS.map(row)),
      sec('연결 방식', MODES.map(row)),
      sec('단축키', [keys(LAUNCHER_KEYS)]),
      sec('호스트 보안 · VDD', HOST.map(row)),
    ];
  }
  function viewerKeys(moveShortcut) {
    const lines = VIEWER_KEYS.slice();
    if (moveShortcut) lines.splice(2, 0, [moveShortcut, '창 옮기기']);
    return keys(lines.concat([['', '로컬 단축키는 원격 PC로 보내지 않습니다.']]));
  }

  /* 런처: 오른쪽 360px 글래스 시트 (Esc · ×) */
  let sheet = null;
  function openSheet() {
    if (sheet) { sheet.close('toggle'); return; }
    if (TD.dialogOpen()) return;
    sheet = TD.dialog({
      class: 'guide-sheet', size: 'side', title: t('도움말'), closeLabel: t('도움말 닫기'),
      body: h('div', { class: 'dlg-b guide-body' }, launcherSections()),
      onClose: () => { sheet = null; },
    });
    sheet.back.classList.add('guide-back');
  }
  // 언어를 바꾸면 열린 시트를 다시 그림
  TD.i18n.onChange(() => {
    if (!sheet) return;
    sheet.titleEl.textContent = t('도움말');
    const x = sheet.el.querySelector('.dlg-x'); if (x) { x.setAttribute('aria-label', t('도움말 닫기')); x.dataset.tip = t('닫기 · Esc'); }
    const b = sheet.el.querySelector('.guide-body'); if (b) b.replaceChildren(...launcherSections());
  });

  TD.guide = { launcherSections, viewerKeys, VIEWER_KEYS, openSheet };
})();

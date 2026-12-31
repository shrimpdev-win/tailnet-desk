/* i18n v0.3 — 동기 실행(첫 페인트 전 언어 확정 · 깜빡임 0).
 * - gettext 방식: 한국어 원문이 곧 키입니다. TD.t('{name}에 연결 중', { name }) → 현재 언어 문장.
 *   ko 사전은 항등, en · zh · ja 는 scripts/i18n/<lang>.js 가 TD.i18n.add(lang, { 원문: 번역 }) 로 등록합니다.
 * - DOM 에는 textContent · setAttribute 만 씁니다(HTML 주입 0건 · CSP 'self').
 * - 정적 HTML: data-i18n(글자) · data-i18n-attr="aria-label data-tip placeholder"(속성) — 원문은 WeakMap 에 보관해 언어를 몇 번 바꿔도 다시 적용됩니다.
 * - "system" 은 navigator.languages 로 해석하고 결과를 localStorage['td.lang'] 에 캐시, <html lang> 을 갱신합니다.
 * - 창 간 동기화: tailnet://ui-preferences-changed (ipc) + storage 이벤트(td.langPref) 폴백.
 * - 백엔드 오류: "[td:<code>] <detail>" 접두사 → 코드별 문장, 접두사가 없으면 알려진 영문 Rust 문구를 번역, 그 외는 원문. */
(function () {
  'use strict';
  var TD = (window.TD = window.TD || {});
  var LANGS = ['ko', 'en', 'zh', 'ja'];
  var HTML_LANG = { ko: 'ko', en: 'en', zh: 'zh-CN', ja: 'ja' };
  var NAMES = { ko: '한국어', en: 'English', zh: '中文(简体)', ja: '日本語' };
  var DICTS = { ko: {}, en: {}, zh: {}, ja: {} };
  var LANG_KEY = 'td.lang', PREF_KEY = 'td.langPref';
  var missing = new Set();
  var subs = [];
  var orig = new WeakMap(); // el → { text, attrs: { name: 원문 } }

  function store(k, v) { try { localStorage.setItem(k, v); } catch (e) { /* 저장소 차단 */ } }
  function read(k) { try { return localStorage.getItem(k); } catch (e) { return null; } }

  /* navigator.languages → ko · en · zh · ja (그 외 언어는 영어) */
  function systemLang() {
    var list = (navigator.languages && navigator.languages.length ? navigator.languages : [navigator.language || 'en']);
    for (var i = 0; i < list.length; i++) {
      var b = String(list[i] || '').toLowerCase();
      if (b.indexOf('ko') === 0) return 'ko';
      if (b.indexOf('zh') === 0) return 'zh';
      if (b.indexOf('ja') === 0) return 'ja';
      if (b.indexOf('en') === 0) return 'en';
    }
    return 'en';
  }
  function resolve(pref) { return LANGS.indexOf(pref) >= 0 ? pref : systemLang(); }

  var pref = read(PREF_KEY) || 'system';
  if (pref !== 'system' && LANGS.indexOf(pref) < 0) pref = 'system';
  var q = /[?&]lang=(system|ko|en|zh|ja)\b/.exec(location.search); // QA · 미리보기 전용
  var qaLock = q ? q[1] : null; // ?lang= 은 설정 동기화보다 우선(사용자가 직접 고를 때만 해제)
  if (q) pref = q[1];
  var lang = resolve(pref);
  document.documentElement.setAttribute('lang', HTML_LANG[lang]);
  if (!qaLock) store(LANG_KEY, lang);

  function fmt(s, vars) {
    if (!vars) return s;
    return s.replace(/\{(\w+)\}/g, function (m, k) { return Object.prototype.hasOwnProperty.call(vars, k) && vars[k] != null ? String(vars[k]) : m; });
  }
  /** TD.t(원문, { 변수 }) */
  function t(src, vars) {
    var s = String(src == null ? '' : src);
    var out = s;
    if (lang !== 'ko' && s) {
      var d = DICTS[lang];
      if (Object.prototype.hasOwnProperty.call(d, s)) out = d[s];
      else missing.add(s);
    }
    return fmt(out, vars);
  }
  function add(l, dict) { if (DICTS[l]) Object.assign(DICTS[l], dict); }
  // Shared strings in LANGS order. The Korean source doubles as the lookup key.
  [
    ['빠른 액션', 'Quick actions', '快捷操作', 'クイックアクション'],
    ['빠른 액션 열기', 'Open quick actions', '打开快捷操作', 'クイックアクションを開く'],
    ['빠른 액션 편집', 'Edit quick actions', '编辑快捷操作', 'クイックアクションを編集'],
    ['빠른 액션 검색', 'Search quick actions', '搜索快捷操作', 'クイックアクションを検索'],
    ['빠른 액션 검색 및 편집', 'Find and edit actions', '搜索并编辑快捷操作', 'アクションを検索・編集'],
    ['검색 결과가 없습니다', 'No results', '没有搜索结果', '検索結果がありません'],
    ['독 표시 전환', 'Show or hide dock', '显示或隐藏程序坞', 'ドックの表示を切り替え'],
    ['독 설정', 'Dock settings', '程序坞设置', 'ドック設定'],
    ['표시 방식', 'Display', '显示方式', '表示方法'],
    ['항상 표시', 'Pinned', '始终显示', '常に表示'],
    ['열 수', 'Columns', '列数', '列数'],
    ['1열', '1 column', '1 列', '1 列'],
    ['2열', '2 columns', '2 列', '2 列'],
    ['위로 이동', 'Move up', '上移', '上に移動'],
    ['아래로 이동', 'Move down', '下移', '下に移動'],
    ['새 액션', 'New action', '新操作', '新規アクション'],
    ['새 액션을 추가하세요', 'Add an action to get started', '请添加快捷操作', 'アクションを追加してください'],
    ['삭제', 'Delete', '删除', '削除'],
    ['검색', 'Search', '搜索', '検索'],
    ['키보드', 'Keyboard', '键盘', 'キーボード'],
    ['별', 'Star', '星标', '星'],
    ['파일 탐색기', 'File Explorer', '文件资源管理器', 'エクスプローラー'],
    ['원격 키 조합', 'Remote key combination', '远程组合键', 'リモートのキー操作'],
    ['클릭 후 조합 입력', 'Click and press a shortcut', '点击后按下组合键', 'クリックしてキーを入力'],
    ['조합을 누르세요', 'Press a combination', '请按下组合键', 'キーを押してください'],
    ['한 번 더 눌러 실행', 'Press again to run', '再次按下以执行', 'もう一度押して実行'],
    ['수정키와 일반 키를 함께 선택하세요', 'Choose a modifier and a key', '请选择修饰键和普通键', '修飾キーと通常のキーを選択してください'],
    ['Ctrl+Alt+Del과 Win+L은 사용할 수 없습니다', 'Ctrl+Alt+Del and Win+L are unavailable', '无法使用 Ctrl+Alt+Del 和 Win+L', 'Ctrl+Alt+Del と Win+L は使えません'],
    ['이름을 1~64자로 입력하세요', 'Enter a name of 1–64 characters', '请输入 1 到 64 个字符的名称', '名前は 1～64 文字で入力してください'],
    ['지원하지 않는 단축키입니다', 'Unsupported shortcut', '不支持此快捷键', '未対応のショートカットです'],
    ['이미 사용 중인 단축키입니다', 'Shortcut already in use', '此快捷键已被使用', '使用中のショートカットです'],
    ['다른 창에서 변경했습니다. 편집기를 다시 여세요', 'Changed in another window. Reopen the editor.', '其他窗口已更改设置。请重新打开编辑器。', '別のウィンドウで変更されました。編集画面を開き直してください'],
    ['빠른 액션을 저장하지 못했습니다', 'Could not save actions', '无法保存快捷操作', 'アクションを保存できませんでした'],
    ['빠른 액션을 불러오지 못했습니다', 'Could not load actions', '无法加载快捷操作', 'アクションを読み込めませんでした'],
    ['빠른 액션을 실행하지 못했습니다', 'Could not run the action', '无法执行快捷操作', 'アクションを実行できませんでした'],
    ['지금은 빠른 액션을 실행할 수 없습니다', 'Actions are unavailable right now', '暂时无法执行快捷操作', '現在アクションを実行できません'],
    ['이 PC는 빠른 액션을 지원하지 않습니다', 'Quick actions are unavailable on this PC', '此电脑不支持快捷操作', 'この PC はクイックアクションに対応していません'],
    ['Alt+드래그', 'Alt+drag', 'Alt+拖动', 'Alt+ドラッグ'],
    ['붙은 창 분리', 'Detach docked window', '分离吸附的窗口', 'ドッキングしたウィンドウを分離'],
    ['보안 화면에서는 파일과 클립보드 전송이 일시 중지됩니다', 'File and clipboard transfers are paused on the secure desktop.', '安全桌面上暂停文件和剪贴板传输。', 'セキュアデスクトップではファイルとクリップボードの転送が一時停止します。'],
    ['남은 모니터 모두 따로 열기', 'Open each remaining monitor in a new window', '将剩余显示器分别在新窗口中打开', '残りのモニターをそれぞれ別のウィンドウで開く'],
    ['추천', 'Recommended', '推荐', '推奨'],
    ['가상 모니터 제거 중…', 'Removing virtual monitor…', '正在移除虚拟显示器…', '仮想モニターを削除中…'],
    ['처리 중…', 'Working…', '处理中…', '処理中…'],
    ['관리 중인 가상 모니터 {n}개', 'Managed virtual monitors ({n})', '托管的虚拟显示器（{n} 台）', '管理中の仮想モニター（{n} 台）'],
    ['UAC 제어', 'UAC control', 'UAC 控制', 'UAC 制御'],
    ['UAC 보안 화면 제어', 'UAC secure desktop control', 'UAC 安全桌面控制', 'UAC セキュアデスクトップの制御'],
    ['활성', 'Active', '已启用', '有効'],
    ['미허용 — 설치 시 허용 필요', 'Off — allow during installation', '未允许 — 请在安装时允许', '未許可 — インストール時に許可が必要です'],
    ['설정 › 시스템 · VDD에서 UAC 보안 화면 제어 상태를 확인하세요.', 'Check UAC control in Settings › System · VDD.', '在设置 › 系统 · VDD 中查看 UAC 控制状态。', '設定 › システム · VDD で UAC 制御の状態を確認できます。'],
    ['보기 전용에서는 가상 모니터를 변경할 수 없습니다', 'Virtual monitors cannot be changed in view-only mode.', '仅查看模式下无法更改虚拟显示器。', '表示専用モードでは仮想モニターを変更できません。'],
    ['원격 PC에 MttVDD 드라이버가 설치되어 있지 않습니다 · 원격 PC 설정 › 시스템·VDD에서 설치하세요', 'MttVDD is missing. Install it on the remote PC in Settings › System · VDD.', '远程电脑未安装 MttVDD 驱动。请在远程电脑的设置 › 系统 · VDD 中安装。', 'MttVDD が未導入です。リモート PC の設定 › システム · VDD からインストールしてください。'],
    ["원격 PC에서 '원격에서 가상 화면 추가/제거 허용'이 꺼져 있습니다 · 원격 PC 설정 › 시스템·VDD에서 켜 주세요", 'Remote display changes are off. Allow adding and removing virtual displays on the remote PC in Settings › System · VDD.', '远程电脑未允许远程增删虚拟屏幕。请在远程电脑的设置 › 系统 · VDD 中启用。', '仮想画面の追加と削除が無効です。リモート PC の設定 › システム · VDD で許可してください。'],
    ['원격 PC에 쓸 수 있는 가상 모니터가 없습니다 · 원격 PC가 화면 복제 중이면 ‘확장’으로 바꾸고, 아니면 Virtual Driver Control에서 화면 수를 늘려 주세요', 'No virtual monitor is free on the remote PC · If it duplicates its screens, change that to “Extend”. Otherwise increase the display count in Virtual Driver Control', '远程电脑没有可用的虚拟显示器 · 如果它正在复制屏幕，请改为“扩展”；否则请在 Virtual Driver Control 中增加屏幕数量', 'リモート PC に使える仮想モニターがありません · 画面を複製している場合は「拡張」に変え、そうでなければ Virtual Driver Control で画面数を増やしてください'],
    ['쓸 수 있는 가상 모니터가 없습니다 · Virtual Driver Control에서 화면 수를 늘려 주세요', 'No virtual monitor is free · Increase the display count in Virtual Driver Control', '没有可用的虚拟显示器 · 请在 Virtual Driver Control 中增加屏幕数量', '使える仮想モニターがありません · Virtual Driver Control で画面数を増やしてください'],
    ['이 PC가 화면을 복제하고 있어 가상 모니터를 추가할 수 없습니다 · Windows 디스플레이 설정에서 ‘확장’으로 바꾸세요', 'This PC duplicates its screens, so no virtual monitor can be added · Change that to “Extend” in Windows display settings', '此电脑正在复制屏幕，因此无法添加虚拟显示器 · 请在 Windows 显示设置中改为“扩展”', 'この PC は画面を複製しているため、仮想モニターを追加できません · Windows のディスプレイ設定で「拡張」に変えてください'],
    ['가상 —', 'Virtual —', '虚拟 —', '仮想 —'],
    ['원격 PC 재시작 후 MttVDD 드라이버를 사용할 수 있습니다', 'Restart the remote PC to use the MttVDD driver.', '重启远程电脑后即可使用 MttVDD 驱动。', 'リモート PC を再起動すると MttVDD ドライバーを使用できます。'],
    ['원격 PC에서 모니터를 확인하지 못했습니다 · 원격 PC 설정 › 시스템·VDD에서 드라이버 상태를 확인하세요', 'Could not detect monitors. Check the driver on the remote PC in Settings › System · VDD.', '无法检测显示器。请在远程电脑的设置 › 系统 · VDD 中检查驱动状态。', 'モニターを検出できません。リモート PC の設定 › システム · VDD でドライバーを確認してください。'],
    ['원격 연결', 'Connect remotely', '远程连接', 'リモート接続'],
    ['별칭 설정…', 'Set alias…', '设置别名…', '別名を設定…'],
    ['별칭 바꾸기…', 'Change alias…', '更改别名…', '別名を変更…'],
    ['IP 복사', 'Copy IP', '复制 IP', 'IP をコピー'],
    ['IP를 복사했습니다', 'IP address copied', '已复制 IP 地址', 'IP アドレスをコピーしました'],
    ['Windows 시작 시 자동 실행', 'Start with Windows', '随 Windows 启动', 'Windows 起動時に自動実行'],
    ['로그인하면 트레이에서 조용히 시작합니다', 'Start in the system tray when you sign in', '登录后在系统托盘中静默启动', 'サインイン時にタスクトレイで起動します'],
    ['설치된 TailnetDesk 프로그램에서만 자동 실행을 설정할 수 있습니다', 'Install TailnetDesk to enable automatic startup', '安装 TailnetDesk 后才能设置自动启动', '自動起動の設定には TailnetDesk のインストールが必要です'],
    [
      '작업 관리자의 시작 앱에서 자동 실행이 꺼져 있습니다. Windows 설정에서 TailnetDesk를 다시 켜 주세요.',
      'Startup is disabled in Task Manager. Turn TailnetDesk back on under Startup apps in Windows Settings.',
      '任务管理器中的启动项已禁用。请在 Windows 设置的“启动”中重新启用 TailnetDesk。',
      'タスク マネージャーで自動起動が無効になっています。Windows の設定の「スタートアップ」で TailnetDesk を再度有効にしてください。',
    ],
    ['가상 모니터 {n}', 'Virtual monitor {n}', '虚拟显示器 {n}', '仮想モニター {n}'],
    ['주 모니터', 'Primary', '主显示器', 'メイン'],
    ['보조 모니터', 'Secondary', '副显示器', 'サブ'],
    ['TailnetDesk 관리', 'Managed by TailnetDesk', '由 TailnetDesk 管理', 'TailnetDesk が管理'],
    ['관리 대상 아님', 'Unmanaged', '非托管', '管理対象外'],
    ['붙이면 함께 이동 · Alt로 분리', 'Docked windows move together · Alt-drag to detach', '吸附后一起移动 · 按住 Alt 拖动可分离', 'ドッキング後は一緒に移動 · Alt を押しながらドラッグで分離'],
    ['상대 PC에서 전송을 시작하지 못했습니다', 'The remote PC couldn’t start the transfer', '远程电脑无法开始传输', '相手のPCで転送を開始できませんでした'],
    ['상대 PC의 잠금을 풀고 제어 권한을 확인하세요', 'Unlock the remote PC and check control permission', '请解锁远程电脑并检查控制权限', '相手のPCのロックを解除し、操作権限を確認してください'],
    ['상대 PC에 로그인한 사용자를 확인할 수 없습니다', 'Couldn’t verify the signed-in user on the remote PC', '无法验证远程电脑上当前登录的用户', '相手のPCのログインユーザーを確認できません'],
    ['상대 PC의 수신 폴더와 쓰기 권한을 확인하세요', 'Check the remote PC’s inbox and write permissions', '请检查远程电脑的接收文件夹和写入权限', '相手のPCの受信フォルダーと書き込み権限を確認してください'],
    ['상대 PC에 저장하지 못했습니다 · 여유 공간을 확인하세요', 'Couldn’t save on the remote PC. Check available space', '无法保存到远程电脑，请检查可用空间', '相手のPCに保存できません。空き容量を確認してください'],
    ['파일 이름과 크기를 확인하세요', 'Check the file name and size', '请检查文件名和大小', 'ファイル名とサイズを確認してください'],
    ['원격 PC에서 파일을 선택할 수 없습니다', 'Can’t open the file picker on the remote PC', '无法在远程电脑上选择文件', 'リモートPCでファイルを選択できません'],
    ['원격 PC에서 선택한 파일을 읽을 수 없습니다', 'Can’t read the file selected on the remote PC', '无法读取远程电脑上选择的文件', 'リモートPCで選択したファイルを読み取れません'],
    // PC별 접근 제어: 발신 연결 잠금 · 수신 정책(항상 승인 / 수신 차단)
    ['연결 잠금', 'Connection lock', '连接锁定', '接続ロック'],
    ['항상 승인', 'Always ask', '每次审批', '毎回承認'],
    ['수신 차단', 'Incoming blocked', '已阻止接入', '受信ブロック'],
    ['차단 · 잠금', 'Blocked · Locked', '阻止 · 锁定', 'ブロック · ロック'],
    ['승인 · 잠금', 'Ask · Locked', '审批 · 锁定', '承認 · ロック'],
    ['항상 승인 필요', 'Always require approval', '始终需要审批', '毎回承認を必須にする'],
    ['원격 받지 않기 (수신 차단)', 'Block incoming connections', '不接受远程连接(阻止接入)', 'リモート接続を受け付けない(受信ブロック)'],
    ['내 PC에서 실수로 연결하지 않게 막습니다', 'Prevents accidental connections from my PC', '防止从我的电脑误连', '自分のPCからの誤接続を防ぎます'],
    ['PIN이나 24시간 인증 유지 없이 매번 승인 창에서 확인합니다', 'Asks every time, even with a PIN or 24-hour sign-in', '即使有 PIN 或保持认证 24 小时,每次也要审批', 'PINや認証の24時間維持があっても、毎回承認画面で確認します'],
    ['들어오는 접속만 거절합니다 · 목록에는 그대로 보입니다', 'Only refuses incoming connections · Stays in the list', '仅拒绝接入 · 列表中仍会显示', '受信だけを拒否します · 一覧には表示されたままです'],
    ['내 PC로 들어오는 연결을 모두 거절합니다', 'Refuses every connection to my PC', '拒绝所有到我的电脑的连接', '自分のPCへの接続をすべて拒否します'],
    ['내 PC에 접속할 때마다 승인이 필요합니다', 'Needs approval for every connection to my PC', '每次连接我的电脑都需要审批', '自分のPCへの接続には毎回承認が必要です'],
    ['내 PC에서 연결하지 못하게 잠갔습니다', 'Connecting from my PC is locked', '已锁定从我的电脑发起的连接', '自分のPCからの接続をロックしています'],
    ['연결 잠금 상태 · 우클릭에서 해제', 'Connection locked · Right-click to unlock', '连接已锁定 · 右键单击可解除', '接続ロック中 · 右クリックで解除'],
    ['연결 잠금 상태입니다 · 우클릭 메뉴에서 해제한 뒤 연결하세요', 'This connection is locked · Unlock it from the right-click menu, then connect', '连接已锁定 · 请先在右键菜单中解除再连接', '接続がロックされています · 右クリックメニューで解除してから接続してください'],
    ['PC별 접근 규칙을 저장하지 못했습니다 · 잠시 후 다시 시도하세요', 'Couldn’t save the access rule for this PC · Try again shortly', '无法保存此电脑的访问规则 · 请稍后重试', 'PC別のアクセスルールを保存できませんでした · しばらくしてから再試行してください'],
    ['허용된 Tailscale 태그가 없는 PC입니다.', 'This PC has no matching Tailscale tag.', '此电脑没有匹配的 Tailscale 标签。', 'このPCには許可された Tailscale タグがありません。'],
    ['태그 제한 설정을 확인할 수 없습니다.', 'Can’t verify the tag restriction.', '无法确认标签限制设置。', 'タグ制限の設定を確認できません。'],
    ['태그 형식과 중복 여부를 확인하세요.', 'Check the tag format and remove any duplicates.', '请检查标签格式并删除重复项。', 'タグの形式と重複がないかを確認してください。'],
    ['현재 테일넷을 다시 확인하세요.', 'Check the current tailnet again.', '请重新确认当前 tailnet。', '現在の tailnet をもう一度確認してください。'],
    ['클립보드 공유 권한이 철회되었습니다', 'Clipboard sharing permission was revoked', '剪贴板共享权限已被撤销', 'クリップボードの共有権限が取り消されました'],
    ['보기 전용 연결에서는 가져올 수 없습니다', "Can't pull in a view-only connection", '仅查看连接无法获取', '表示のみの接続では取得できません'],
    ['{name} 연결을 잠갔습니다', 'Connection to {name} locked', '已锁定到 {name} 的连接', '{name} への接続をロックしました'],
    ['{name} 연결 잠금을 해제했습니다', 'Connection to {name} unlocked', '已解除到 {name} 的连接锁定', '{name} への接続ロックを解除しました'],
    ['{name}의 원격 수신을 차단했습니다', 'Incoming connections from {name} are blocked', '已阻止来自 {name} 的接入', '{name} からの接続をブロックしました'],
    ['{name}의 원격 수신을 차단하고 현재 연결을 끊었습니다', 'Blocked {name} and ended its current connection', '已阻止 {name} 并断开当前连接', '{name} をブロックし、現在の接続を切断しました'],
    ['{name}의 접속은 항상 승인을 받도록 설정했습니다', '{name} now needs approval every time', '{name} 每次连接都需要审批', '{name} からの接続は毎回承認が必要になりました'],
    ['{name}의 접속은 항상 승인을 받도록 설정하고 현재 연결을 끊었습니다', '{name} now needs approval every time. Its current connection was ended', '{name} 每次连接都需要审批,当前连接已断开', '{name} からの接続は毎回承認が必要になりました。現在の接続は切断しました'],
    ['{name}의 접속을 기본 설정으로 되돌렸습니다', 'Incoming access for {name} is back to default', '已将 {name} 的接入恢复为默认设置', '{name} からの接続を既定の設定に戻しました'],
    ['수신 규칙', 'Incoming rules', '接入规则', '受信ルール'],
    ['{name} 연결 잠금 해제', 'Unlock connection to {name}', '解除到 {name} 的连接锁定', '{name} への接続ロックを解除'],
    // v1.2: 24시간 인증 유지 철회 UX (우클릭 + 설정 요약/모달)
    ['24시간 인증 유지 철회', 'Revoke 24-hour sign-in', '撤销 24 小时认证', '認証の24時間維持を取り消す'],
    ['{name}의 24시간 인증 유지를 철회했습니다', 'Revoked 24-hour sign-in for {name}', '已撤销 {name} 的 24 小时认证', '{name} の認証の24時間維持を取り消しました'],
    ['{n}대', '{n}', '{n} 台', '{n} 台'],
    ['전체 철회', 'Revoke all', '全部撤销', 'すべて取り消す'],
    ['모든 기기의 24시간 인증 유지를 철회했습니다.', 'Revoked 24-hour sign-in for all devices.', '已撤销所有设备的 24 小时认证。', 'すべてのデバイスの認証の24時間維持を取り消しました。'],
  ].forEach(function (row) {
    LANGS.forEach(function (l, i) { DICTS[l][row[0]] = row[i]; });
  });
  function has(src, l) { return Object.prototype.hasOwnProperty.call(DICTS[l || lang] || {}, src); }

  /* 정적 HTML 적용 (몇 번이든 원문 기준으로 다시 적용) */
  function apply(root) {
    var r = root || document;
    var els = r.querySelectorAll ? r.querySelectorAll('[data-i18n], [data-i18n-attr]') : [];
    for (var i = 0; i < els.length; i++) {
      var el = els[i];
      var o = orig.get(el);
      if (!o) { o = { text: null, attrs: {} }; orig.set(el, o); }
      if (el.hasAttribute('data-i18n')) {
        if (o.text == null) o.text = el.getAttribute('data-i18n') || el.textContent;
        el.textContent = t(o.text);
      }
      var names = (el.getAttribute('data-i18n-attr') || '').split(/\s+/).filter(Boolean);
      for (var j = 0; j < names.length; j++) {
        var n = names[j];
        if (!(n in o.attrs)) { if (!el.hasAttribute(n)) continue; o.attrs[n] = el.getAttribute(n); }
        el.setAttribute(n, t(o.attrs[n]));
      }
    }
  }

  function setPref(p, opts) {
    if (qaLock && !(opts && opts.user)) p = qaLock;
    else if (opts && opts.user) qaLock = null;
    var next = p === 'system' || LANGS.indexOf(p) >= 0 ? p : 'system';
    var nextLang = resolve(next);
    var changed = nextLang !== lang;
    pref = next;
    lang = nextLang;
    if (!qaLock) { store(PREF_KEY, pref); store(LANG_KEY, lang); }
    document.documentElement.setAttribute('lang', HTML_LANG[lang]);
    if (changed || (opts && opts.force)) {
      apply(document);
      for (var i = 0; i < subs.length; i++) { try { subs[i](lang, pref); } catch (e) { if (window.console) console.error(e); } }
    }
    return lang;
  }
  function onChange(cb) { subs.push(cb); return function () { var i = subs.indexOf(cb); if (i >= 0) subs.splice(i, 1); }; }
  // 다른 창이 바꾼 언어 (ui-preferences-changed 이벤트가 없는 환경의 폴백)
  window.addEventListener('storage', function (e) { if (e.key === PREF_KEY && e.newValue && e.newValue !== pref) setPref(e.newValue); });
  window.addEventListener('languagechange', function () { if (pref === 'system') setPref('system'); });

  /* ---------- 백엔드 오류 → 현재 언어 ---------- */
  var CODES = {
    'firewall.unauthorized': '방화벽 규칙을 바꿀 권한이 없습니다 · 관리자 권한(UAC) 확인과 TailnetDeskSvc 실행 상태를 확인하세요',
    'firewall.uacCancelled': '관리자 권한 확인(UAC)을 취소했습니다',
    'firewall.timeout': '방화벽 규칙 변경 시간이 초과되었습니다 · 완료 후 상태를 자동으로 다시 확인합니다',
    'firewall.busy': '이전 방화벽 규칙 변경이 아직 진행 중입니다 · 잠시 후 다시 시도하세요',
    'firewall.foreignRule': '같은 포트를 쓰는 다른 방화벽 규칙이 있어 바꾸지 않았습니다',
    'firewall.ownRuleChanged': 'TailnetDesk 방화벽 규칙이 바뀌었거나 꺼져 있습니다 · Windows 방화벽에서 이 규칙을 지운 뒤 다시 시도하세요',
    'firewall.tailscaleOffline': 'Tailscale이 꺼져 있어 방화벽 규칙을 만들 수 없습니다',
    'tailscale.signatureFailed': 'Tailscale 서명 확인에 실패했습니다 · 공식 Tailscale 설치 파일로 다시 설치하거나 인터넷 연결 후 다시 시도하세요',
    'preferences.unreadable': '설정 파일을 읽을 수 없어 저장하지 않았습니다 · 잠시 후 다시 시도하세요',
    'preferences.reloaded': '저장된 설정을 다시 불러왔습니다 · 바꾸려던 설정을 다시 적용하세요',
    'preferences.outOfStep': '설정을 저장하지 못했습니다 · Windows 서비스에는 새 값이 남아 있을 수 있으니 표시된 값을 확인하고 원하는 값으로 다시 바꾸세요',
    'service.unavailable': 'TailnetDeskSvc 서비스에 연결할 수 없습니다',
    'host.adminRequired': '이 작업에는 Windows 관리자 확인(UAC)이 필요합니다. 다시 시도한 뒤 확인 창에서 허용하세요.',
    'host.elevationFailed': 'Windows 관리자 확인(UAC)을 시작하지 못했습니다. TailnetDesk 서비스 설치 상태를 확인하세요.',
    'host.elevationUnclear': '설정이 바뀌었는지 확인하지 못했습니다 · 지금 표시된 값을 확인하세요',
    'host.serviceOutdated': '이 설정을 변경하려면 먼저 TailnetDesk 서비스를 업데이트하세요.',
    'host.ownerRequired': '이 PC의 원격 연결 설정을 저장한 Windows 계정으로 로그인하세요.',
    'host.notPaused': '화면이 아직 공유되고 있습니다 · 다시 시도하거나 연결을 끊으세요',
    'host.notResumed': '화면 공유가 다시 시작되지 않았습니다 · 다시 시도하세요',
    'host.mayBeShared': '화면 공유가 다시 시작되었는지 확인하지 못했습니다 · 상대에게 화면이 보일 수 있습니다',
    'host.notDisconnected': '아직 연결되어 있습니다 · 다시 시도하거나 원격 허용을 끄세요',
    'host.notOff': '원격 허용이 아직 켜져 있습니다 · 다시 시도하세요',
    'host.sessionOver': '이미 끝난 연결입니다 · 지금 연결된 PC가 있는지 확인하세요',
    'host.unchecked': '요청을 보냈지만 결과를 확인하지 못했습니다 · 연결 상태가 확인될 때까지 다시 시도하세요',
    'host.stateChanged': '그사이 설정이 바뀌어 켜지 않았습니다. 지금 표시된 설정을 확인한 뒤 다시 눌러 주세요.',
    'host.approvalGone': '요청이 더는 남아 있지 않습니다. 답변이 처리되었을 수 있으니 현재 연결 상태를 확인해 주세요.',
    'host.offline': 'Tailscale에 연결한 뒤 다시 시도하세요.',
    'firewall.unknown': '방화벽 규칙이 바뀌었는지 확인하지 못했습니다 · 잠시 후 상태를 다시 확인하세요',
    'firewall.failed': '방화벽 규칙을 바꾸지 못했습니다',
    'clipboard.viewOnly': '보기 전용 연결에서는 클립보드를 보낼 수 없습니다',
    'transfer.notFound': '전송 기록을 찾을 수 없습니다 · 파일이 옮겨졌거나 삭제되었습니다',
    'prefs.failed': '설정을 저장하지 못했습니다',
    'clipboard.unavailable': '클립보드 공유를 사용할 수 없습니다 · 상대 PC에서 공유가 꺼져 있을 수 있습니다',
    'clipboard.busy': '다른 프로그램이 클립보드를 쓰고 있거나 방금 바뀌었습니다 · 잠시 후 다시 시도하세요',
    'clipboard.noAnswer': '원격 PC가 클립보드를 보내지 않았습니다 · 내용이 있는지 확인하고 다시 시도하세요',
    'clipboard.empty': '주고받을 클립보드 내용이 없습니다',
    'clipboardFiles.empty': '복사한 파일이 없습니다. 탐색기에서 파일을 복사하세요.',
    'clipboardFiles.blocked': '보호된 클립보드의 파일은 보낼 수 없습니다.',
    'clipboardFiles.limit': '한 번에 최대 8개 파일까지 보낼 수 있습니다 · 다시 고르세요',
    'clipboardFiles.unsupported': '이 PC의 일반 파일만 보낼 수 있습니다. 폴더, 링크, 공유 경로, 10GB 초과 파일은 제외하세요.',
    'clipboardFiles.changed': '파일 확인이 만료되었거나 클립보드가 바뀌었습니다. 다시 확인하세요.',
    'clipboardFiles.busy': '클립보드를 읽지 못했습니다. 잠시 후 다시 시도하세요.',
    'clipboard.invalid': '지원하지 않거나 너무 큰 클립보드 내용입니다',
    'clipboard.unsupported': '상대 PC가 이 기능을 지원하지 않습니다 · 상대 PC의 앱을 업데이트하세요',
    // v0.4 (§11)
    'tofu.mismatch': '상대 PC 인증서 지문이 바뀌었습니다 · 다시 연결해 확인하세요',
    'connect.cancelled': '연결을 취소했습니다',
    'session.reconnecting': '상대 PC가 이전 연결의 복구를 기다리고 있습니다 · 잠시 후 다시 시도하세요',
    'reconnect.hostBack': '다시 연결을 눌러 인증하세요.',
    'reconnect.declined': '상대 PC에서 연결을 거부했습니다',
    'reconnect.peerChanged': '테일넷 정보가 바뀌었습니다 · 다시 연결하세요',
    'codec.retryLimit': '이 세션의 HEVC 재시도 한도에 도달했습니다. 다시 연결한 후 시도하세요.',
    'codec.cooldown': 'H.264를 선택한 후 60초가 지나면 HEVC를 다시 선택할 수 있습니다.',
    'file.receiveDirUnavailable': '받은 파일 저장 위치를 사용할 수 없습니다 · 설정에서 폴더를 다시 고르세요',
    'fileReceiveDir.expired': '폴더 선택이 만료되었습니다 · 폴더를 다시 고르세요',
    'fileReceiveDir.notWritable': '이 폴더에 쓸 수 없습니다 · 다른 폴더를 고르세요',
    'fileReceiveDir.forbidden': '시스템 · 프로그램 폴더에는 저장할 수 없습니다',
    'fileReceiveDir.invalid': '로컬 고정 드라이브의 일반 폴더만 고를 수 있습니다',
    'fileReceiveDir.busy': '폴더 선택 창이 이미 열려 있습니다',
    'files.tooMany': '한 번에 최대 8개 파일까지 보낼 수 있습니다 · 다시 고르세요',
    'files.busy': '파일 선택 창이 이미 열려 있습니다',
    'alias.invalid': '별칭은 1~48자로 입력하세요 · 제어 문자는 쓸 수 없습니다',
    'alias.limit': '별칭은 최대 64대까지 저장할 수 있습니다',
    'autostart.notInstalled': '설치된 TailnetDesk 프로그램에서만 자동 실행을 설정할 수 있습니다',
    'autostart.disabled': '작업 관리자의 시작 앱에서 자동 실행이 꺼져 있습니다. Windows 설정에서 TailnetDesk를 다시 켜 주세요.',
    'autostart.failed': 'Windows 자동 실행 설정을 바꾸지 못했습니다',
    'vdd.notInstalled': '가상 모니터 드라이버가 준비되지 않았습니다',
    'vdd.installFailed': '가상 모니터 드라이버를 설치하지 못했습니다 · 서명 확인에 실패했거나 설치가 취소되었습니다',
    'vdd.installUnverified': '설치 프로그램은 끝났지만 가상 모니터 드라이버를 확인하지 못했습니다 · 잠시 후 상태를 새로고침하고, 계속 보이지 않으면 다시 설치하세요',
    'vdd.installTimeout': '설치 대기 시간이 10분을 지났습니다 · 기존 설치기가 계속 실행 중일 수 있으니 완료 후 상태를 새로고침하세요',
    'vdd.restartRequired': 'PC를 다시 시작해야 가상 모니터를 쓸 수 있습니다',
    'vdd.denied': '원격 PC에서 가상 화면 추가 · 제거를 허용하지 않았습니다',
    'file.denied': '파일 전송 권한이 없습니다',
    'file.tooMany': '한 번에 최대 8개 파일까지 보낼 수 있습니다 · 다시 고르세요',
    'file.receiveDirExpired': '폴더 선택이 만료되었습니다 · 폴더를 다시 고르세요',
    'file.receiveDirInvalid': '로컬 고정 드라이브의 일반 폴더만 고를 수 있습니다',
    'file.receiveDirProtected': '시스템 · 프로그램 폴더에는 저장할 수 없습니다',
    'file.busy': '다른 파일을 전송 중입니다',
    'auth.rememberExpired': '24시간 인증 유지를 사용할 수 없습니다. 다시 인증하세요.',
    'auth.rememberUnavailable': '24시간 인증 유지를 변경하지 못했습니다. 잠시 후 다시 시도하세요.',
    'auth.rememberViewOnly': '보기 전용으로 승인된 연결입니다. 제어하려면 연결을 종료하고 다시 인증하세요.',
    'auth.pinRequired': '상대 PC가 잠금 또는 로그인 화면입니다. 무인 PIN을 입력하세요.',
    'auth.pinUnavailable': '상대 PC에서 무인 PIN 연결을 허용하지 않습니다 · 상대 PC의 설정 › 원격 수신 보안을 확인하세요',
    'auth.modeUnavailable': '상대 PC에서 이 인증 방식을 허용하지 않습니다 · 상대 PC의 설정 › 원격 수신 보안을 확인하세요',
    'host.scopeChanged': 'Tailscale 계정이나 주소가 바뀌어 원격 허용을 껐습니다 · 확인한 뒤 다시 켜세요',
    'desktop.unavailable': '상대 PC 화면을 쓸 수 없습니다 · 그 PC가 잠겨 있으면 잠금을 풀고 다시 연결하세요. 잠긴 채로 연결하려면 그 PC에 무인 PIN이 필요합니다',
    'file.pickerUnavailable': '파일 선택 창을 열 수 없습니다',
    'vdd.addFailed': '가상 모니터를 추가하지 못했습니다',
    'vdd.removeFailed': '가상 모니터를 제거하지 못했습니다',
    'vdd.noFreeSlot': '가상 모니터 여유 슬롯이 없습니다 · 사용하지 않는 가상 모니터를 제거하세요',
    'vdd.policyDisabled': '원격 PC 설정에서 가상 모니터 추가·제거를 허용하세요',
    'vdd.timeout': '가상 모니터 요청 시간이 초과되었습니다 · 화면 목록을 확인하세요',
    'vdd.paused': '상대가 화면 공유를 일시 중지해 결과를 확인하지 못했습니다 · 공유가 다시 시작되면 모니터 목록을 확인하세요',
    'vdd.primaryMonitor': '주 모니터 또는 유일한 모니터는 제거할 수 없습니다',
    'vdd.enumerationError': '모니터 목록을 읽지 못했습니다 · 드라이버 상태를 확인하세요',
    'vdd.busy': '화면을 변경하는 중입니다 · 잠시 후 다시 시도하세요',
    'vdd.unavailable': '지금은 가상 모니터를 변경할 수 없습니다 · 연결 상태를 확인하세요',
    'vdd.displayUnavailable': '지금은 가상 모니터를 변경할 수 없습니다 · 연결 상태를 확인하세요',
    'vdd.limit': '가상 모니터를 더 만들 수 없습니다',
    'vdd.invalid': '지원하지 않는 해상도입니다',
    'vdd.notManaged': 'TailnetDesk가 만든 가상 모니터만 제거할 수 있습니다',
    'vdd.unsupported': '이 드라이버는 가상 화면 추가 · 제거를 지원하지 않습니다',
    // PC별 접근 제어
    'peer.outboundLocked': '연결 잠금 상태입니다 · 우클릭 메뉴에서 해제한 뒤 연결하세요',
    'peer.viewOnlyKept': '다른 Tailscale 네트워크에서 만든 제한이라 해제하지 못했습니다 · 그 네트워크에 연결한 뒤 다시 해제하세요',
    'peer.policyUnavailable': 'PC별 접근 규칙을 저장하지 못했습니다 · 잠시 후 다시 시도하세요',
    // v1.2 ② 재부팅 후 로그인 전 원격 접속 · Tailscale Unattended
    'prelogin.uacCancelled': '관리자 권한 확인(UAC)을 취소했습니다',
    'prelogin.notElevated': '관리자 권한이 필요합니다 · UAC 확인 창에서 허용하세요',
    'prelogin.pinRequired': '재부팅 후 로그인 전 접속을 켜려면 먼저 무인 PIN을 설정하세요',
    'prelogin.policyBlocked': 'Tailscale UnattendedMode가 조직 정책(never)으로 차단되어 있습니다',
    'prelogin.tailscaleUnavailable': 'Tailscale Unattended 모드를 켜지 못했습니다 · Tailscale 설치와 실행 상태를 확인하세요',
    'prelogin.untrustedBinary': '설치된 TailnetDesk 서비스 실행 파일을 검증하지 못했습니다',
    'prelogin.unclear': '로그인 전 원격 접속이 켜졌는지 확실하지 않습니다 · 잠시 뒤 다시 확인하거나 꺼 두세요',
    'prelogin.timeout': '제시간에 끝나지 않아 바뀌었는지 확실하지 않습니다 · 잠시 뒤 상태를 다시 확인하세요',
    'prelogin.failed': '로그인 전 원격 접속 설정을 바꾸지 못했습니다',
    // v1.2 수동 업데이트 확인 (설정 → 정보 전용)
    'update.busy': '확인 중',
    'update.cooldown': '잠시 후 다시 시도해 주세요.',
    'update.openFailed': '다운로드 페이지를 열지 못했습니다.',
    'update.failed': '공식 사이트에 연결하지 못했습니다. 네트워크 상태를 확인한 뒤 다시 시도해 주세요.',
    'update.httpError': '공식 사이트에 연결하지 못했습니다. 네트워크 상태를 확인한 뒤 다시 시도해 주세요.',
    'update.invalidResponse': '공식 사이트에 연결하지 못했습니다. 네트워크 상태를 확인한 뒤 다시 시도해 주세요.',
    'update.tooLarge': '공식 사이트에 연결하지 못했습니다. 네트워크 상태를 확인한 뒤 다시 시도해 주세요.',
    // v1.3 오프라인 2FA OTP · 1회용 접속 코드 · 보안 기록 · 포인터 표시 구조화 오류
    'totp.invalidCode': 'OTP 코드가 일치하지 않습니다 · 인증 앱의 6자리 코드를 다시 확인하세요',
    'totp.notConfigured': '먼저 2차 인증 OTP를 등록하세요',
    'otc.limit': '활성 1회용 접속 코드는 최대 5개까지 발급할 수 있습니다',
    'otc.invalidTtl': '지원하지 않는 1회용 접속 코드 유효 시간입니다',
    'otc.unknown': '해당 1회용 접속 코드를 찾을 수 없습니다',
    'host.invalidDisarmTime': '자동 해제 시각은 현재보다 이후로 설정하세요',
    'host.securityUnavailable': '원격 수신 보안 설정을 읽거나 저장하지 못했습니다 · 잠시 후 다시 시도하세요',
    'service.fileInUse': '설정을 읽거나 저장하지 못했습니다 · TailnetDesk 파일이 사용 중입니다. 잠시 후 다시 시도하세요',
    'service.rejected': 'TailnetDeskSvc 서비스가 요청을 거부했습니다 · 권한과 설정을 확인하세요',
    'diag.exportUnavailable': '진단 요약 저장 창을 열 수 없습니다',
    'diag.exportBusy': '진단 요약 저장 창이 이미 열려 있습니다',
    'diag.exportType': '진단 요약은 .txt 파일로만 저장할 수 있습니다',
    'diag.exportStale': '미리보기가 오래되어 저장하지 못했습니다 · 진단 요약을 다시 연 뒤 저장하세요',
    'diag.exportFailed': '진단 요약 파일을 저장하지 못했습니다 · 경로 권한과 여유 공간을 확인하세요',
    'pointer.unsupported': '상대 PC가 포인터 표시 기능을 지원하지 않거나 꺼져 있습니다',
    otp_required: '2차 인증 OTP 코드가 필요합니다 · PIN과 함께 6자리 OTP를 입력하세요',
    totp_only_required: '상대 PC는 6자리 OTP 인증이 필요합니다',
    otc_unavailable: '1회용 접속 코드가 만료되었거나 사용할 수 없습니다',
    totp_unsupported: '상대 PC가 OTP 또는 1회용 접속 코드를 지원하지 않습니다 · 앱을 업데이트하세요',
    // v1.3.x 설정 접근 보호 오류
    'settings.locked': '현재 원격 세션에서는 설정을 변경할 수 없습니다 · 화면을 일시정지하거나 연결 종료 후 변경하세요',
    'settings.authRequired': '설정을 열거나 바꾸려면 등록해 둔 PIN이나 OTP를 입력해야 합니다',
    'settings.invalidOtp': 'OTP 코드가 일치하지 않습니다 · 직전 코드는 재사용할 수 없으니 새 6자리 코드를 입력하세요',
    'settings.invalidCredentials': 'PIN 또는 OTP가 일치하지 않습니다',
    'settings.rateLimited': '인증 시도가 너무 많습니다 · 잠시 후 다시 시도하세요',
    'settings.recoveryPinWorks': '설정 보호를 복구했습니다. 무인 PIN은 다시 정상이라 그대로 두었습니다. PIN을 잊어버렸다면 PIN과 OTP를 삭제하고 새로 정하세요.',
    'settings.recoveryRequired': '설정 보호 저장소를 읽을 수 없습니다 · 설정 보호를 복구하세요',
    'settings.recoveryIncomplete': '일부 항목을 초기화하지 못했습니다 · 이전 PIN이나 24시간 인증 유지 기기가 남아 있을 수 있으니 복구를 다시 실행하세요',
    'owner.cancelled': '본인 확인을 취소했습니다',
    'owner.failed': '본인 확인에 실패했습니다 · 다시 시도하세요',
    'owner.locked': 'Windows 계정이 잠겨 본인 확인을 할 수 없습니다 · 잠시 후 다시 시도하세요',
    'owner.unavailable': '본인 확인 창을 열지 못했습니다 · 다시 시도하세요',
    'settings.revisionConflict': '다른 창에서 설정이 바뀌었습니다 · 다시 열어 확인하세요',
    'settings.proofRequired': '설정 잠금을 켜려면 등록해 둔 PIN이나 OTP를 먼저 확인해야 합니다',
    'settings.activeSession': '원격 연결을 모두 끊은 뒤 설정 보호를 복구하세요',
    'settings.serviceRequired': '설정 잠금은 Windows 서비스가 설치된 환경에서만 사용할 수 있습니다',
    'settings.pinRequired': '먼저 무인 PIN을 설정하세요',
    'settings.appliedUnread': '설정 보호를 바꿨지만 바뀐 상태를 다시 읽지 못했습니다 · 잠시 후 새로고침하세요',
    'settings.failed': '설정 보호를 바꾸지 못했습니다 · 잠시 후 다시 시도하세요',
    'settings.timeout': '설정 보호 변경이 제시간에 끝나지 않았습니다 · 현재 상태를 확인하세요',
    'host.disabled': '상대 PC에서 원격 허용이 꺼져 있습니다 · 상대 PC에서 켠 뒤 다시 연결하세요',
    'desktop.captureUnavailable': '상대 PC의 화면을 가져올 수 없습니다 · 상대 PC의 모니터와 그래픽 드라이버를 확인한 뒤 다시 연결하세요',
    'auth.noModes': '상대 PC에 사용할 수 있는 인증 방식이 없습니다 · 상대 PC의 설정 › 원격 수신 보안을 확인하세요',
    'auth.dataUnavailable': '상대 PC가 저장된 인증 정보를 읽지 못했습니다 · 잠시 후 다시 시도하고, 계속되면 상대 PC에서 PIN이나 OTP를 다시 설정하세요',
    'actions.reservedKey': '뷰어의 모니터 확대에서 사용하는 단축키입니다 · 다른 키를 고르세요',
    'actions.fileFailed': '설정 파일을 읽거나 쓸 수 없습니다 · 다른 프로그램이 사용 중이거나 권한이 없을 수 있습니다. 잠시 후 다시 시도하세요',
    'file.hostTooLarge': '상대 PC의 파일이 너무 커서 받을 수 없습니다',
    'file.hostInUse': '상대 PC에서 다른 프로그램이 파일을 사용하고 있습니다 · 그 프로그램을 닫고 다시 시도하세요',
    'file.hostNotLocal': '상대 PC의 네트워크 폴더에 있는 파일은 받을 수 없습니다 · 그 PC의 드라이브로 복사한 뒤 다시 시도하세요',
    'file.hostOnlineOnly': '클라우드에만 있는 파일입니다 · 상대 PC에서 파일을 내려받은 뒤 다시 시도하세요',
    'otc.limitOthers': '다른 계정이 만든 1회용 접속 코드가 너무 많아 새로 만들 수 없습니다 · 그 코드가 만료되거나 취소된 뒤 다시 시도하세요',
    'settings.unsupported': '설치된 Windows 서비스 버전이 설정 보호를 지원하지 않습니다 · 앱을 업데이트하세요',
  };
  /* 모르는 하위 코드 → 같은 계열의 일반 안내 */
  var FAMILY = {
    fileReceiveDir: '이 폴더는 받은 파일 저장 위치로 쓸 수 없습니다',
    file: '파일 전송이 중단되었습니다 · 다시 시도하세요',
    files: '파일을 보내지 못했습니다',
    vdd: '가상 모니터 작업을 완료하지 못했습니다',
    alias: '별칭을 저장하지 못했습니다',
    clipboard: '클립보드를 주고받지 못했습니다',
    firewall: '방화벽 규칙을 바꾸지 못했습니다',
    prelogin: '로그인 전 원격 접속 설정을 바꾸지 못했습니다',
    update: '공식 사이트에 연결하지 못했습니다. 네트워크 상태를 확인한 뒤 다시 시도해 주세요.',
    totp: '2차 인증 OTP 설정을 완료하지 못했습니다',
    otc: '1회용 접속 코드 작업을 완료하지 못했습니다',
    diag: '진단 요약 작업을 완료하지 못했습니다',
    pointer: '포인터 표시를 보내지 못했습니다',
  };
  var KNOWN = [
    // §11.2 PIN RateLimited: 실제 남은 시간 전달 ("Rate limited: 60s")
    [/^Rate limited(?::\s*(\d+)\s*s)?/i, function (m) { return m[1] ? t('PIN을 여러 번 틀려 잠시 잠겼습니다 · {n}초 뒤 다시 시도하세요', { n: m[1] }) : t('PIN을 여러 번 틀려 잠시 잠겼습니다 · 잠시 뒤 다시 시도하세요'); }],
    [/tls identity error: deadline has elapsed|deadline has elapsed/i, '상대 PC 응답이 늦어 연결 확인 시간이 지났습니다 · 다시 시도하세요'],
    [/^Fingerprint discovery failed/i, '상대 PC 인증서를 확인하지 못했습니다 · 다시 시도하세요'],
    [/^Firewall update not authorized or failed/i, '방화벽 규칙을 바꾸지 못했습니다 · 권한이 없거나 서비스가 응답하지 않습니다'],
    [/^Tailscale is offline/i, 'Tailscale이 꺼져 있습니다'],
    [/^At most four remote PCs/i, '동시에 최대 4대까지 연결할 수 있습니다'],
    [/^At most six viewer windows/i, '뷰어 창은 최대 6개까지 열 수 있습니다'],
    [/^Connection declined/i, '상대 PC에서 연결을 거부했습니다'],
    [/^(Connection|Session) cancelled|^Cancelled$/i, '연결을 취소했습니다'],
    [/^Session ended/i, '세션이 종료되었습니다'],
    [/^Session busy/i, '세션이 사용 중입니다'],
    [/^Peer is offline$/i, '테일넷에서 오프라인'],
    [/^(Peer not verified|Unverified peer|Unknown peer in current tailnet|Invalid peer|peer not verified)/i, '현재 테일넷에서 확인되지 않은 PC입니다'],
    [/^Host fingerprint (changed|was revoked)|^Fingerprint changed or expired/i, '상대 PC 인증서 지문이 바뀌었습니다 · 다시 연결해 확인하세요'],
    [/^Clipboard unavailable/i, '클립보드를 사용할 수 없습니다'],
    [/^Clipboard permission revoked/i, '클립보드 공유 권한이 철회되었습니다'],
    [/^Interactive desktop unavailable/i, CODES['desktop.unavailable']],
    [/^Completion unconfirmed/i, '완료 여부 미확인 · 상대 PC를 확인하세요'],
    [/^File saved, completion unconfirmed/i, '상대 PC에는 완료로 표시되지 않을 수 있습니다'],
    [/^File too large/i, '파일이 너무 큽니다'],
    [/^File transfer busy/i, '다른 파일을 전송 중입니다'],
    [/^File offer (declined|refused)/i, '상대 PC에서 전송을 시작하지 못했습니다'],
    [/^File receive requires control/i, '상대 PC의 잠금을 풀고 제어 권한을 확인하세요'],
    [/^File receive user unavailable/i, '상대 PC에 로그인한 사용자를 확인할 수 없습니다'],
    [/^Download unavailable/i, '상대 PC의 수신 폴더와 쓰기 권한을 확인하세요'],
    [/^Download failed/i, '상대 PC에 저장하지 못했습니다 · 여유 공간을 확인하세요'],
    [/^Invalid file offer metadata/i, '파일 이름과 크기를 확인하세요'],
    [/^Host file picker unavailable/i, '원격 PC에서 파일을 선택할 수 없습니다'],
    [/^Host file unavailable/i, '원격 PC에서 선택한 파일을 읽을 수 없습니다'],
    [/^File transfer is unavailable/i, '파일 전송을 사용할 수 없습니다'],
    [/^Download no longer exists/i, '받은 파일이 더 이상 없습니다'],
    [/^Remote control unavailable/i, '원격 제어를 사용할 수 없습니다'],
    [/^Host does not support quick actions/i, '이 PC는 빠른 액션을 지원하지 않습니다'],
    // The backend says this one in Korean only, and the viewer has already read the new settings.
    [/^빠른 액션 설정이 변경되었거나 만료되었습니다/, '빠른 액션 설정이 바뀌었습니다 · 다시 시도하세요'],
    [/^Viewer unavailable or already connected/i, '뷰어를 열 수 없거나 이미 연결되어 있습니다'],
    [/^Invalid or unsupported monitor selection/i, '이 모니터 조합은 열 수 없습니다'],
    [/^(Wrong monitor|Unknown monitor|Monitor unavailable|Unsubscribed monitor|No subscribed monitor available)/i, '모니터를 사용할 수 없습니다'],
    [/^Host already connected/i, '상대 PC에 다른 연결이 있거나 확인 중입니다 · 잠시 후 다시 시도하세요'],
    [/^Host does not advertise SendSas/i, '상대 PC가 Ctrl+Alt+Del 보내기를 지원하지 않습니다'],
    [/^SoftwareSASGeneration policy is not enabled$/i, '상대 PC에서 Ctrl+Alt+Del 정책(SoftwareSASGeneration)이 꺼져 있습니다 · 작업 관리자는 빠른 액션(Ctrl+Shift+Esc)을 사용하세요'],
    [/^Ctrl\+Alt\+Del could not be sent$/i, '상대 PC에서 Ctrl+Alt+Del을 보내지 못했습니다 · 잠시 후 다시 시도하세요'],
    [/^SAS unavailable for this session$/i, '이 연결에서는 Ctrl+Alt+Del을 보낼 수 없습니다 · 상대 PC의 UAC 보안 화면 제어를 확인하세요'],
    [/^Tailnet changed|^Peer (identity )?changed/i, '테일넷 정보가 바뀌었습니다 · 다시 연결하세요'],
    [/^Launcher required/i, '런처 창에서만 할 수 있습니다'],
    [/^Invalid language/i, '지원하지 않는 언어입니다'],
    [/^Application closing/i, '앱을 종료하는 중입니다'],
    [/^Unauthorized file (transfer|stream)|^Transfer permission revoked/i, '파일 전송 권한이 없습니다'],
    [/^Invalid PIN/i, 'PIN이 올바르지 않습니다'],
    [/^PIN required/i, 'PIN을 입력하세요'],
    [/^PIN (verification busy|worker unavailable)/i, 'PIN 확인이 진행 중입니다 · 잠시 후 다시 시도하세요'],
    [/^PIN request superseded/i, '그 사이 다른 변경이 있어 이 PIN 변경은 적용하지 않았습니다'],
    [/^Approval timed out/i, '상대 PC에서 응답하지 않아 승인 시간이 지났습니다'],
    [/^Host disabled/i, '상대 PC에서 원격 허용이 꺼져 있습니다'],
    [/^(TLS fingerprint mismatch|Saved fingerprint changed)/i, '상대 PC 인증서 지문이 바뀌었습니다 · 다시 연결해 확인하세요'],
    [/^Fingerprint confirmation cancelled/i, '연결을 취소했습니다'],
    [/^(Authentication timeout|Hello timeout|Expected (authentication|hello)|Invalid authentication message|Hello rejected|Host identity or authentication mode mismatch)/i, '상대 PC와 인증하지 못했습니다 · 두 PC의 앱 버전을 확인하세요'],
    [/^(Reconnect attempts exhausted|Heartbeat lost|Connection closed|Send (failed|timeout)|Sender closed|TLS handshake failed|Recovery socket unavailable|Resume|Host session changed|Invalid resume|Missing rotated credential|Unexpected resume|Invalid recovery frame|Missing (endpoint|peer|verified peer))/i, '연결이 끊어졌습니다 · 다시 연결하세요'],
    [/^(Session unavailable|Unknown (viewer )?session|Missing session|Invalid session|No active viewer)/i, '세션이 종료되었습니다'],
    [/^(Tailscale status unavailable|Local Tailscale IPv4 address required|Missing local address|Missing tailnet)/i, 'Tailscale 상태를 읽을 수 없습니다 · Tailscale이 켜져 있는지 확인하세요'],
    [/^Cannot open transfer folder/i, '저장 폴더를 열지 못했습니다'],
    [/^Cannot copy transfer path/i, '파일 경로를 복사하지 못했습니다'],
    [/^Expected a regular file/i, '10 GiB 이하의 일반 파일만 보낼 수 있습니다'],
    [/^Directory links are not allowed/i, '폴더 · 링크는 보낼 수 없습니다'],
    [/^(Drop a local file|Local file path required)/i, '이 PC의 파일을 창에 놓으세요'],
    [/^(File size or SHA-256 mismatch|Remote file verification failed)/i, '파일 검증에 실패했습니다 · 다시 보내세요'],
    [/^Too many files with this name/i, '같은 이름의 파일이 너무 많습니다'],
    [/^(Transfer not completed|Local transfer file unavailable|Transfer file name changed|Unknown (file )?transfer)/i, '받은 파일이 더 이상 없습니다'],
    [/^(File|Download|Downloads|Transfers?|Transfer history|Cannot (create|write|flush|publish|validate|inspect|open|read|rewind)|Invalid (file|transfer|collision|path)|Unsafe|Trailing file|Missing (file|download|remote saved|parent|user profile)|Windows directory)/i, '파일 전송이 중단되었습니다 · 다시 시도하세요'],
    [/^(Missing or unauthorized monitor|Monitor (changed|layout unavailable|restore rejected|subscription)|No monitor|Unexpected monitor response|Unsupported monitor geometry|Window set changed|Specify monitorId)/i, '모니터를 사용할 수 없습니다'],
    [/^(Viewer (closed during creation|is closing|required|unavailable)|Wrong viewer|No viewer windows|Focused viewer required|Window index exhausted)/i, '뷰어 창 상태가 바뀌었습니다 · 다시 시도하세요'],
    [/^Preferences unavailable/i, '설정을 저장하지 못했습니다'],
    [/^(Input unavailable|Invalid viewer input|Control busy|Response queue full|Limiter unavailable)/i, '입력을 보내지 못했습니다 · 잠시 후 다시 시도하세요'],
    [/^(Capture ended|Frame (timeout|send failed|slot unavailable|geometry mismatch)|Empty encoded frame|Missing frame|Invalid frame|Truncated frame)/i, '원격 화면을 받지 못했습니다'],
    [/^(Fingerprint store unavailable|Host fingerprint unavailable|Invalid host identity|Unable to protect host identity|Identity serialization failed|Empty DPAPI result|Invalid key size|Random source unavailable|State unavailable|Background task stopped)/i, '앱 내부 상태를 읽지 못했습니다 · 앱을 다시 시작하세요'],
    [/^Invalid (IPv4 address|port)/i, '주소 또는 포트가 올바르지 않습니다'],
    [/^Remote operation rejected/i, '상대 PC가 요청을 처리하지 못했습니다'],
    [/^Unsupported or unauthorized command/i, '상대 PC가 이 명령을 지원하지 않거나 허용하지 않습니다'],
    [/^Use (clipboard commands|monitor subscription manager|session teardown)/i, '지원하지 않는 요청입니다'],
  ];
  function err(e, fallback) {
    var raw = typeof e === 'string' ? e : (e && e.message) || '';
    var m = /^\[td:([A-Za-z0-9_.-]+)\]\s*([\s\S]*)$/.exec(raw);
    if (m) {
      if (CODES[m[1]]) return t(CODES[m[1]]);
      var fam = m[1].split('.')[0];
      if (FAMILY[fam] && !KNOWN.some(function (k) { return k[0].test(m[2]); })) return t(FAMILY[fam]);
      raw = m[2];
    }
    for (var i = 0; i < KNOWN.length; i++) {
      var hit = KNOWN[i][0].exec(raw);
      if (hit) return typeof KNOWN[i][1] === 'function' ? KNOWN[i][1](hit) : t(KNOWN[i][1]);
    }
    // Compact notifications must not echo unrecognized backend details.
    if (fallback) return t(fallback);
    if (raw && has(raw)) return t(raw);
    // 모르는 영문 백엔드 오류: 번역된 안내 + 원문은 지원용 세부 정보로만 (영문 원문이 단독으로 보이지 않게)
    if (/^[\x20-\x7e]+$/.test(raw) && /[a-z]/i.test(raw)) return t('작업을 완료하지 못했습니다 ({detail})', { detail: raw });
    return raw || t('알 수 없는 오류');
  }
  function code(e) {
    var raw = typeof e === 'string' ? e : (e && e.message) || '';
    var m = /^\[td:([A-Za-z0-9_.-]+)\]/.exec(raw);
    return m ? m[1] : null;
  }

  TD.t = t;
  TD.i18n = {
    t: t, add: add, has: has, apply: apply, setPref: setPref, onChange: onChange, err: err, code: code, resolve: resolve, systemLang: systemLang,
    LANGS: LANGS, NAMES: NAMES, CODES: CODES,
    get lang() { return lang; }, get pref() { return pref; }, get missing() { return Array.from(missing); },
    _dicts: DICTS,
  };
})();

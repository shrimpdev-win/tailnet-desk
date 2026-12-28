/* Per-PC quick actions. Korean source followed by en, zh, ja. */
(() => {
  'use strict';
  const rows = [
    ['뷰어 기능 검색', 'Search viewer tools', '搜索查看器功能', 'ビューアー機能を検索'],
    ['빠른 액션 및 뷰어 기능 검색', 'Search quick actions and viewer tools', '搜索快捷操作和查看器功能', 'クイックアクションとビューアー機能を検索'],
    ['로컬 뷰어', 'Local viewer', '本地查看器', 'ローカルビューアー'],
    ['창 옮기기', 'Move window', '移动窗口', 'ウィンドウを移動'],
    ['빠른 액션 닫기', 'Close quick actions', '关闭快捷操作', 'クイックアクションを閉じる'],
    ['빠른 액션 열어 두기', 'Keep quick actions open', '保持快捷操作展开', 'クイックアクションを開いたままにする'],
    ['빠른 액션 설정이 바뀌었습니다 · 다시 시도하세요', 'Quick action settings changed · try again', '快捷操作设置已更改 · 请重试', 'クイックアクションの設定が変更されました · もう一度お試しください'],
    ['F키 선택', 'Choose a function key', '选择功能键', 'ファンクションキーを選択'],
    ['F키', 'F key', 'F 键', 'Fキー'],
    ['키 입력', 'Set key', '设置按键', 'キーを設定'],
    ['키를 누르세요', 'Press a key', '请按键', 'キーを押してください'],
    ['창', 'Window', '窗口', 'ウィンドウ'],
    ['사용자 액션 {n}개', '{n} custom actions', '{n} 个自定义操作', 'カスタムアクション {n} 件'],
    ['추가 버튼을 눌러 빠른 액션을 만드세요.', 'Choose Add to create a quick action.', '点击“添加”来创建快捷操作。', '「追加」を押してクイックアクションを作成してください。'],
    ['사용자 액션은 최대 16개까지 추가할 수 있습니다.', 'You can add up to 16 custom actions.', '最多可以添加 16 个自定义操作。', '追加できるカスタムアクションは16件までです。'],
    ['미리보기', 'Preview', '预览', 'プレビュー'],
    ['표시 이름', 'Display name', '显示名称', '表示名'],
    ['프리셋', 'Presets', '预设', 'プリセット'],
    ['내 아이콘', 'Custom icon', '自定义图标', 'カスタムアイコン'],
    ['파일 선택', 'Choose file', '选择文件', 'ファイルを選択'],
    ['5 MiB 이하의 아이콘 파일을 선택하세요.', 'Choose an icon file up to 5 MiB.', '请选择不超过 5 MiB 的图标文件。', '5 MiB 以下のアイコンファイルを選択してください。'],
    ['가로와 세로가 각각 4096px 이하인 이미지를 선택하세요.', 'Choose an image no wider or taller than 4096 px.', '请选择宽和高均不超过 4096 像素的图片。', '幅と高さがそれぞれ 4096 px 以下の画像を選択してください。'],
    ['PNG, JPEG, WebP 또는 ICO 파일을 선택하세요.', 'Choose a PNG, JPEG, WebP or ICO file.', '请选择 PNG、JPEG、WebP 或 ICO 文件。', 'PNG、JPEG、WebP、ICO のいずれかのファイルを選択してください。'],
    ['이미지를 읽지 못했습니다. 다른 파일을 선택하세요.', 'Cannot read the image. Choose a different file.', '无法读取图片。请选择其他文件。', '画像を読み込めませんでした。別のファイルを選択してください。'],
    ['내 PC 단축키', 'Local shortcut', '本机快捷键', 'ローカルショートカット'],
    ['공통 단축키 ‘{name}’이 우선합니다. 아이콘을 눌러 실행할 수 있습니다.',
      'The shared shortcut for “{name}” takes precedence. Click the icon to run this action.',
      '通用快捷键“{name}”优先。可点击图标执行此操作。',
      '共通ショートカット「{name}」が優先されます。アイコンから実行できます。'],
    ['모니터 확대', 'Enlarge monitor', '放大显示器', 'モニターを拡大'],
    ['‘{name}’에서 이미 사용하는 단축키입니다.', '“{name}” already uses this shortcut.', '“{name}”已使用此快捷键。', 'このショートカットは「{name}」で使用中です。'],
    ['‘{name}’의 빠른 액션, 아이콘, 단축키와 독 설정을 초기화합니다. 저장할 때 적용됩니다.',
      'Reset quick actions, icons, shortcuts and dock settings for “{name}”? Changes take effect when you save.',
      '重置“{name}”的快捷操作、图标、快捷键和程序坞设置？保存后生效。',
      '「{name}」のクイックアクション、アイコン、ショートカット、ドック設定をリセットします。保存時に反映されます。'],
  ];
  window.TD.i18n.LANGS.forEach((lang, i) => {
    window.TD.i18n.add(lang, Object.fromEntries(rows.map(row => [row[0], row[i]])));
  });
})();

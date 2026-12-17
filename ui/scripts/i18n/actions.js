/* Per-PC quick actions. Korean source followed by en, zh, ja. */
(() => {
  'use strict';
  const rows = [
    ['창 옮기기', 'Move window', '移动窗口', 'ウィンドウを移動'],
    ['빠른 액션 닫기', 'Close quick actions', '关闭快捷操作', 'クイックアクションを閉じる'],
    ['빠른 액션 열어 두기', 'Keep quick actions open', '保持快捷操作展开', 'クイックアクションを開いたままにする'],
    ['F키 선택', 'Choose a function key', '选择功能键', 'ファンクションキーを選択'],
    ['F키', 'F key', 'F 键', 'Fキー'],
    ['키 입력', 'Set key', '设置按键', 'キーを設定'],
    ['키를 누르세요', 'Press a key', '请按键', 'キーを押してください'],
    ['실행할 작업', 'Action', '操作', '操作'],
    ['활성 창을 옮길 모니터 선택', 'Choose a monitor for the active window', '选择活动窗口要移到的显示器', 'アクティブなウィンドウの移動先モニターを選択'],
    ['기본 명령', 'Built-in command', '内置命令', '組み込みコマンド'],
    ['기본 명령은 삭제할 수 없습니다.', 'Built-in commands cannot be deleted.', '无法删除内置命令。', '組み込みコマンドは削除できません。'],
    ['사용자 액션 {n}개 · 기본 명령 제외', '{n} custom actions, excluding built-in commands', '{n} 个自定义操作，不含内置命令', 'カスタムアクション {n} 件（組み込みコマンドを除く）'],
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

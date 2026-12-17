/* Korean, English, Simplified Chinese and Japanese. */
(() => {
  'use strict';
  const rows = [
    ['단축키 편집', 'Edit shortcuts', '编辑快捷键', 'ショートカットを編集'],
    ['{name} 단축키 변경', 'Change shortcut for {name}', '更改“{name}”的快捷键', '「{name}」のショートカットを変更'],
    ['{key}+드래그', '{key}+drag', '{key}+拖动', '{key}+ドラッグ'],
    ['붙이면 함께 이동 · {key}로 분리', 'Move docked windows together · Hold {key} to detach', '吸附后一起移动 · 按住 {key} 分离', 'ドッキング時は一緒に移動 · {key} で分離'],
    ['지정 안 함', 'Unassigned', '未设置', '未設定'],
    ['개별 설정', 'Custom', '自定义', '個別設定'],
    ['항목을 눌러 변경하세요. 이 PC에 연결할 때 적용됩니다.', 'Click a row to edit. Saved for this PC.', '点击项目进行编辑。仅在连接此电脑时生效。', '項目を押して変更します。この PC への接続時に適用されます。'],
    ['새 단축키 입력 · Backspace로 지우기 · Esc로 취소', 'Press a shortcut · Backspace to clear · Esc to cancel', '按下快捷键 · Backspace 清除 · Esc 取消', 'キーを入力 · Backspace で解除 · Esc でキャンセル'],
    ['F1~F12 또는 Ctrl+Alt와 문자·숫자 조합을 사용하세요.', 'Try F1–F12 or Ctrl+Alt with a letter or number.', '请使用 F1–F12 或 Ctrl+Alt 加字母或数字。', 'F1～F12 または Ctrl+Alt と英数字の組み合わせをお試しください。'],
    ['단축키를 저장하지 못했습니다', 'Could not save shortcuts', '无法保存快捷键', 'ショートカットを保存できませんでした'],
    ['단축키를 불러오지 못했습니다', 'Could not load shortcuts', '无法加载快捷键', 'ショートカットを読み込めませんでした'],
    ['다른 창에서 단축키를 변경했습니다. 다시 불러오세요.', 'Shortcuts changed in another window. Reload to continue.', '其他窗口已更改快捷键。请重新加载。', '別のウィンドウでショートカットが変更されました。再読み込みしてください。'],
    ['단축키 다시 불러오기', 'Reload shortcuts', '重新加载快捷键', 'ショートカットを再読み込み'],
  ];
  window.TD.i18n.LANGS.forEach((lang, i) => {
    window.TD.i18n.add(lang, Object.fromEntries(rows.map(row => [row[0], row[i]])));
  });
})();

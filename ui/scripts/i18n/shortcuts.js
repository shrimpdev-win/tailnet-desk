/* Korean, English, Simplified Chinese and Japanese. */
(() => {
  'use strict';
  const rows = [
    ['단축키 편집', 'Edit shortcuts', '编辑快捷键', 'ショートカットを編集'],
    ['{name} 단축키 변경', 'Change shortcut for {name}', '更改“{name}”的快捷键', '「{name}」のショートカットを変更'],
    ['{name} 단축키 지우기', 'Clear shortcut for {name}', '清除“{name}”的快捷键', '「{name}」のショートカットを解除'],
    ['{key}+드래그', '{key}+drag', '{key}+拖动', '{key}+ドラッグ'],
    ['붙이면 함께 이동 · {key}로 분리', 'Move docked windows together · Hold {key} to detach', '吸附后一起移动 · 按住 {key} 分离', 'ドッキング時は一緒に移動 · {key} で分離'],
    ['지정 안 함', 'Unassigned', '未设置', '未設定'],
    ['개별 설정', 'Custom', '自定义', '個別設定'],
    ['모든 원격 PC에 같은 단축키가 적용됩니다.', 'These shortcuts apply to all remote PCs.', '这些快捷键适用于所有远程电脑。', 'すべての接続先で同じショートカットを使用します。'],
    ['‘{name}’보다 이 단축키가 우선합니다. 빠른 액션은 아이콘으로 실행할 수 있습니다.',
      'This shortcut overrides “{name}”. Its quick action icon still works.',
      '此快捷键优先于“{name}”。仍可点击图标执行快捷操作。',
      'このショートカットが「{name}」より優先されます。アイコンからは引き続き実行できます。'],
    ['키나 조합을 누르세요. 같은 항목을 다시 누르면 입력이 취소됩니다.', 'Press a key or combination. Click the row again to cancel.', '按下单个键或组合键。再次点击此项可取消。', 'キーまたは組み合わせを入力します。もう一度押すと取り消します。'],
    ['키를 인식하지 못했습니다. 다시 눌러 주세요.', 'Key not recognized. Please try again.', '未识别按键，请重试。', 'キーを認識できませんでした。もう一度入力してください。'],
    ['연결 끊기는 Ctrl · Alt · Shift · Win만으로 지정할 수 없습니다. 다른 키와 함께 누르세요.', 'Ctrl, Alt, Shift and Win alone cannot be used to disconnect. Press them together with another key.', '不能只用 Ctrl、Alt、Shift 或 Win 断开连接。请与其他键一起按下。', 'Ctrl・Alt・Shift・Win だけでは切断に割り当てられません。ほかのキーと一緒に押してください。'],
    ['단축키를 저장하지 못했습니다', 'Could not save shortcuts', '无法保存快捷键', 'ショートカットを保存できませんでした'],
    ['단축키를 불러오지 못했습니다', 'Could not load shortcuts', '无法加载快捷键', 'ショートカットを読み込めませんでした'],
    ['다른 창에서 단축키를 변경했습니다. 다시 불러오세요.', 'Shortcuts changed in another window. Reload to continue.', '其他窗口已更改快捷键。请重新加载。', '別のウィンドウでショートカットが変更されました。再読み込みしてください。'],
    ['단축키 다시 불러오기', 'Reload shortcuts', '重新加载快捷键', 'ショートカットを再読み込み'],
  ];
  window.TD.i18n.LANGS.forEach((lang, i) => {
    window.TD.i18n.add(lang, Object.fromEntries(rows.map(row => [row[0], row[i]])));
  });
})();

/* Viewer toolbar and performance readout. Korean source followed by en, zh, ja. */
(() => {
  'use strict';
  const rows = [
    ['툴바 고정', 'Pin toolbar', '固定工具栏', 'ツールバーを固定'],
    ['툴바 고정 해제', 'Unpin toolbar', '取消固定工具栏', 'ツールバーの固定を解除'],
    ['툴바 펼치기', 'Show toolbar', '展开工具栏', 'ツールバーを開く'],
    ['툴바 접기', 'Hide toolbar', '收起工具栏', 'ツールバーを閉じる'],
    ['드래그하거나 방향키로 이동', 'Drag or use arrow keys to move', '拖动或使用方向键移动', 'ドラッグまたは矢印キーで移動'],
    ['성능 정보', 'Performance', '性能信息', 'パフォーマンス情報'],
    ['성능 정보 분리', 'Detach performance readout', '分离性能信息', 'パフォーマンス情報を分離'],
    ['성능 정보를 툴바에 합치기', 'Return performance readout to toolbar', '将性能信息放回工具栏', 'パフォーマンス情報をツールバーに戻す'],
    ['성능 정보 이동', 'Move performance readout', '移动性能信息', 'パフォーマンス情報を移動'],
    ['툴바와 성능 정보 위치 복원', 'Reset toolbar and performance positions', '重置工具栏和性能信息的位置', 'ツールバーとパフォーマンス情報の位置をリセット'],
    ['마우스를 올려도 열리지 않고 막대를 눌러야 열립니다', 'Click the handle to open the toolbar. Hovering won’t open it.', '点击横条打开工具栏。悬停时不会打开。', 'バーをクリックしてツールバーを開きます。マウスを重ねても開きません。'],
  ];
  window.TD.i18n.LANGS.forEach((lang, i) => {
    window.TD.i18n.add(lang, Object.fromEntries(rows.map(row => [row[0], row[i]])));
  });
})();

/* Viewer toolbar and performance readout. Korean source followed by en, zh, ja. */
(() => {
  'use strict';
  const rows = [
    ['툴바에 {name} 표시', 'Show {name} on toolbar', '在工具栏显示{name}', 'ツールバーに「{name}」を表示'],
    ['툴바에서 숨기기', 'Hide from toolbar', '从工具栏隐藏', 'ツールバーから隠す'],
    ['툴바에 표시', 'Show on toolbar', '在工具栏显示', 'ツールバーに表示'],
    ['파일 관리', 'File manager', '文件管理', 'ファイル管理'],
    ['내 PC → {peer}', 'This PC → {peer}', '本机 → {peer}', 'このPC → {peer}'],
    ['{peer} → 내 PC', '{peer} → This PC', '{peer} → 本机', '{peer} → このPC'],
    ['받음', 'Received', '已接收', '受信済み'],
    ['전송 기록을 불러오지 못했습니다', 'Couldn’t load transfer history', '无法加载传输记录', '転送履歴を読み込めませんでした'],
    ['상대 PC의 앱을 업데이트하세요', 'Update the app on the remote PC', '请更新远程电脑上的应用', 'リモートPC側のアプリを更新してください'],
    ['원격 PC에서 선택 중…', 'Choosing on the remote PC…', '正在远程电脑上选择…', 'リモートPCで選択中…'],
    ['원격 PC에서 파일을 선택하세요', 'Choose a file on the remote PC', '请在远程电脑上选择文件', 'リモートPCでファイルを選択してください'],
    ['파일 관리 닫기', 'Close file manager', '关闭文件管理', 'ファイル管理を閉じる'],
    ['보낸 파일', 'Sent', '已发送', '送信済み'],
    ['받은 파일', 'Received', '已接收', '受信済み'],
    ['파일 가져오기', 'Get files', '获取文件', 'ファイルを取得'],
    ['원격 파일 선택', 'Choose remote file', '选择远程文件', 'リモートファイルを選択'],
    ['다시 가져오기', 'Get again', '重新获取', '再取得'],
    ['{file} 다시 가져오기', 'Get {file} again', '重新获取 {file}', '{file} を再取得'],
    ['아직 보낸 파일이 없습니다', 'No files sent yet', '尚未发送文件', '送信したファイルはまだありません'],
    ['아직 받은 파일이 없습니다', 'No files received yet', '尚未接收文件', '受信したファイルはまだありません'],
    ['받은 파일을 확인할 수 없습니다', 'Couldn’t load received files', '无法读取已接收的文件', '受信したファイルを確認できません'],
    ['드래그 앤 드롭을 사용할 수 없습니다', 'Drag-and-drop is unavailable', '无法使用拖放', 'ドラッグ＆ドロップは利用できません'],
    ['이 PC에서 앱을 실행한 뒤 받은 파일입니다', 'Files received on this PC since app startup', '本机在应用启动后接收的文件', 'アプリ起動後にこの PC で受信したファイルです'],
    ['이 PC의 수신 폴더', 'This PC’s inbox', '本机接收文件夹', 'この PC の受信フォルダー'],
    ['이 PC의 수신 폴더 · 최대 20개', 'This PC’s inbox · up to 20 recent files', '本机接收文件夹 · 最近 20 个文件', 'この PC の受信フォルダー · 最新 20 件'],
    ['배경 투명도', 'Background transparency', '背景透明度', '背景の透明度'],
    ['클릭으로만 열기', 'Open only on click', '仅点击时打开', 'クリック時のみ開く'],
    ['툴바 · 빠른 액션 공통', 'Toolbar and Quick Actions', '工具栏与快捷操作通用', 'ツールバーとクイックアクション共通'],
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
    ['접힌 위치에 마우스를 대면 화살표가 보입니다', 'Move near the folded toolbar to reveal its arrow.', '将鼠标移到收起的位置即可看到箭头。', '閉じた位置にポインターを合わせると矢印が現れます。'],
  ];
  window.TD.i18n.LANGS.forEach((lang, i) => {
    window.TD.i18n.add(lang, Object.fromEntries(rows.map(row => [row[0], row[i]])));
  });
})();

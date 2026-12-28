/* v1.2 수동 업데이트 확인 (설정 → 정보 전용) 4개 언어 사전.
 * Korean source followed by en, zh, ja. */
(() => {
  'use strict';
  const rows = [
    ['업데이트', 'Updates', '更新', 'アップデート'],
    [
      '직접 확인할 때만 공식 사이트(shrimpdev.win)에 연결합니다.',
      'Connects to the official site (shrimpdev.win) only when you check manually.',
      '仅在您手动检查时连接官方网站 (shrimpdev.win)。',
      '手動で確認したときのみ公式サイト (shrimpdev.win) に接続します。',
    ],
    ['업데이트 확인', 'Check for updates', '检查更新', 'アップデートを確認'],
    ['최신 버전', 'Up to date', '已是最新版本', '最新バージョン'],
    ['v{ver} 사용 가능', 'v{ver} available', 'v{ver} 可用', 'v{ver} が利用可能'],
    ['다운로드 열기', 'Open download', '打开下载页', 'ダウンロードを開く'],
    ['확인 실패', 'Check failed', '检查失败', '確認に失敗'],
    [
      '공식 사이트에 연결하지 못했습니다. 네트워크 상태를 확인한 뒤 다시 시도해 주세요.',
      'Could not reach the official site. Check your network and try again.',
      '无法连接到官方网站。请检查网络后重试。',
      '公式サイトに接続できませんでした。ネットワークを確認して再試行してください。',
    ],
    ['잠시 후 다시 시도해 주세요.', 'Please try again in a moment.', '请稍后再试。', 'しばらくしてからもう一度お試しください。'],
    ['다운로드 페이지를 열지 못했습니다.', 'Could not open the download page.', '无法打开下载页面。', 'ダウンロードページを開けませんでした。'],
    ['변경 내역', 'Release notes', '更新说明', '変更内容'],
  ];
  const langs = ['ko', 'en', 'zh', 'ja'];
  langs.forEach((lang, i) => {
    const dict = {};
    for (const row of rows) dict[row[0]] = row[i];
    window.TD.i18n.add(lang, dict);
  });
})();

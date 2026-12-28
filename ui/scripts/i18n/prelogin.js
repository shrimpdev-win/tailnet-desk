/* v1.2 ② 재부팅 후 로그인 전 원격 접속 · Tailscale Unattended 4개 언어 사전.
 * Korean source followed by en, zh, ja. */
(() => {
  'use strict';
  const rows = [
    ['재부팅 후 로그인 전 원격 접속', 'Pre-login remote access after reboot', '重启后登录前远程访问', '再起動後のサインイン前リモート接続'],
    [
      '켜면 Windows를 다시 시작한 뒤 로그인 화면에서도 무인 PIN으로 바로 원격 접속할 수 있습니다.\n관리자 권한 확인(UAC) 1회로 서비스 전역 설정 · UAC 화면 제어 · Tailscale Unattended를 함께 구성합니다.',
      'When on, you can connect with your unattended PIN directly at the Windows sign-in screen after a reboot.\nOne UAC approval configures machine-wide service scope, UAC screen control, and Tailscale Unattended mode together.',
      '开启后，重启 Windows 后也可在登录界面直接使用无人值守 PIN 远程连接。\n只需确认一次管理员权限 (UAC)，即可同时配置系统级服务作用域、UAC 屏幕控制和 Tailscale 无人值守模式。',
      'オンにすると、Windows の再起動後もサインイン画面から無人 PIN ですぐにリモート接続できます。\n管理者権限確認 (UAC) 1回でシステム全体設定・UAC画面制御・Tailscale Unattended をまとめて構成します。',
    ],
    ['Tailscale Unattended 꺼짐', 'Tailscale Unattended off', 'Tailscale 无人值守已关闭', 'Tailscale Unattended オフ'],
    ['무인 PIN 필요', 'Unattended PIN required', '需要无人值守 PIN', '無人 PIN が必要'],
    ['정책 차단', 'Blocked by policy', '已被策略阻止', 'ポリシーでブロック'],
    ['Tailscale 확인 필요', 'Check Tailscale', '请检查 Tailscale', 'Tailscale を確認'],
    ['Tailscale 켜기', 'Enable Tailscale', '开启 Tailscale', 'Tailscale を有効化'],
    ['Tailscale Unattended 켜기', 'Enable Tailscale Unattended', '开启 Tailscale 无人值守模式', 'Tailscale Unattended を有効にする'],
    ['Tailscale Unattended 켜짐', 'Tailscale Unattended enabled', '已开启 Tailscale 无人值守模式', 'Tailscale Unattended を有効にしました'],
    ['로그인 전 원격 접속 켜짐', 'Pre-login remote access enabled', '已开启登录前远程访问', 'サインイン前リモート接続を有効にしました'],
    ['로그인 전 원격 접속 꺼짐', 'Pre-login remote access disabled', '已关闭登录前远程访问', 'サインイン前リモート接続を無効にしました'],
    [
      '준비됨 · 재부팅 후 Windows 로그인 화면에서도 무인 PIN으로 연결할 수 있습니다',
      'Ready · Connect at the Windows sign-in screen after reboot with your unattended PIN',
      '已就绪 · 重启后可在 Windows 登录界面通过无人值守 PIN 连接',
      '準備完了 · 再起動後も Windows サインイン画面から無人 PIN で接続できます',
    ],
    [
      'Tailscale Unattended가 꺼져 있어 재부팅 후 로그인 전 연결이 열리지 않습니다 · 옆 버튼으로 바로 켤 수 있습니다',
      'Tailscale Unattended is off, so Tailscale won’t stay online before sign-in · Use the button next to it to enable',
      'Tailscale 无人值守未开启，重启登录前不会保持在线 · 点击旁边按钮即可一键开启',
      'Tailscale Unattended がオフのためサインイン前は接続できません · 隣のボタンですぐ有効にできます',
    ],
    [
      '재부팅 후 로그인 전 접속을 켜려면 먼저 무인 PIN을 설정하세요',
      'Set an unattended PIN first to enable pre-login remote access',
      '请先设置无人值守 PIN，再开启登录前远程访问',
      'サインイン前リモート接続を有効にするには、先に無人 PIN を設定してください',
    ],
    [
      'Tailscale UnattendedMode가 조직 정책(never)으로 차단되어 있습니다',
      'Tailscale UnattendedMode is blocked by organization policy (never)',
      'Tailscale UnattendedMode 已被组织策略 (never) 阻止',
      'Tailscale UnattendedMode が組織ポリシー (never) でブロックされています',
    ],
    [
      '켜면 관리자 확인(UAC) 1회로 재부팅 후 로그인 화면 접속을 자동 구성합니다',
      'Turn on to configure post-reboot sign-in screen access with a single UAC approval',
      '开启后仅需确认一次 UAC，即可自动配置重启后的登录界面远程访问',
      'オンにすると UAC 確認 1回で再起動後のサインイン画面接続を自動構成します',
    ],
    [
      'Tailscale 상태를 확인하지 못했습니다 · Tailscale이 설치·실행 중인지 확인하세요',
      'Could not verify Tailscale state · Check that Tailscale is installed and running',
      '无法确认 Tailscale 状态 · 请检查 Tailscale 是否已安装并运行',
      'Tailscale の状態を確認できません · インストールと実行状態を確認してください',
    ],
    [
      '관리자 권한 확인(UAC)을 취소했습니다',
      'Administrator elevation (UAC) was cancelled',
      '已取消管理员权限确认 (UAC)',
      '管理者権限の確認 (UAC) をキャンセルしました',
    ],
    [
      '관리자 권한이 필요합니다 · UAC 확인 창에서 허용하세요',
      'Administrator privileges are required · Approve the UAC prompt',
      '需要管理员权限 · 请在 UAC 确认窗口中允许',
      '管理者権限が必要です · UAC 確認ダイアログで許可してください',
    ],
    [
      'Tailscale Unattended 모드를 켜지 못했습니다 · Tailscale 설치와 실행 상태를 확인하세요',
      'Could not enable Tailscale Unattended mode · Check that Tailscale is installed and running',
      '无法开启 Tailscale 无人值守模式 · 请检查 Tailscale 安装与运行状态',
      'Tailscale Unattended モードを有効にできませんでした · インストールと実行状態を確認してください',
    ],
    [
      '설치된 TailnetDesk 서비스 실행 파일을 검증하지 못했습니다',
      'Could not verify the installed TailnetDesk service executable',
      '无法验证已安装的 TailnetDesk 服务可执行文件',
      'インストール済みの TailnetDesk サービス実行ファイルを検証できませんでした',
    ],
    ['꺼 두기', 'Turn off', '关闭', 'オフにする'],
    ['TailnetDeskSvc가 실행되고 있지 않습니다', 'TailnetDeskSvc is not running', 'TailnetDeskSvc 未运行', 'TailnetDeskSvc は実行されていません'],
    ['TailnetDeskSvc가 응답하지 않습니다', 'TailnetDeskSvc is not responding', 'TailnetDeskSvc 没有响应', 'TailnetDeskSvc が応答しません'],
    [
      '가상 모니터 목록이 바뀌어 제거하지 않았습니다 · 새 목록에서 다시 선택하세요',
      'The list of virtual monitors has changed, so nothing was removed · Choose again from the new list',
      '虚拟显示器列表已更改，因此未移除 · 请在新列表中重新选择',
      '仮想モニターの一覧が変わったため、削除しませんでした · 新しい一覧から選び直してください',
    ],
    ['실행 중 아님', 'Not running', '未运行', '実行されていません'],
    ['응답하지 않음', 'Not responding', '没有响应', '応答なし'],
    [
      '멈췄거나 설치되지 않았습니다 · Windows 서비스 앱에서 시작하거나 TailnetDesk를 다시 설치하세요',
      'Stopped or not installed · Start it in the Windows Services app, or install TailnetDesk again',
      '已停止或未安装 · 请在 Windows“服务”应用中启动，或重新安装 TailnetDesk',
      '停止しているか、インストールされていません · Windows の「サービス」で開始するか、TailnetDesk を再インストールしてください',
    ],
    [
      '잠시 뒤에도 같으면 Windows 서비스 앱에서 TailnetDeskSvc를 다시 시작하세요',
      'If this does not change shortly, restart TailnetDeskSvc in the Windows Services app',
      '如果稍后仍然如此，请在 Windows“服务”应用中重新启动 TailnetDeskSvc',
      'しばらくしても変わらない場合は、Windows の「サービス」で TailnetDeskSvc を再起動してください',
    ],
    [
      '재부팅 후 로그인 전 접속과 UAC 보안 화면 제어에 필요합니다.',
      'Needed for access before sign-in after a restart, and for controlling UAC prompts.',
      '重启后登录前的访问以及控制 UAC 安全桌面需要此服务。',
      '再起動後のサインイン前の接続と、UAC 画面の操作に必要です。',
    ],
    [
      '서비스가 응답하지 않아 켜져 있는지 알 수 없습니다 · 응답하면 실제 상태를 표시합니다',
      'The service isn’t responding, so this may be on or off · The real state appears once it responds',
      '服务没有响应，无法确定是否已开启 · 恢复响应后会显示实际状态',
      'サービスが応答しないため、オンかどうか分かりません · 応答すると実際の状態を表示します',
    ],
    [
      '로그인 전 원격 접속이 켜졌는지 확실하지 않습니다 · 잠시 뒤 다시 확인하거나 꺼 두세요',
      'It’s unclear whether pre-login remote access is on · Check again shortly, or turn it off',
      '无法确定登录前远程访问是否已开启 · 请稍后再次查看，或将其关闭',
      'サインイン前リモート接続がオンになったか分かりません · 少し待って確認するか、オフにしてください',
    ],
    [
      '제시간에 끝나지 않아 바뀌었는지 확실하지 않습니다 · 잠시 뒤 상태를 다시 확인하세요',
      'This took too long, so it’s unclear whether the setting changed · Check its state again shortly',
      '操作超时，无法确定设置是否已更改 · 请稍后再次查看状态',
      '時間内に終わらず、変更されたか分かりません · 少し待って状態を確認してください',
    ],
    [
      '로그인 전 원격 접속 설정을 바꾸지 못했습니다',
      'Could not update pre-login remote access settings',
      '无法更改登录前远程访问设置',
      'サインイン前リモート接続の設定を変更できませんでした',
    ],
  ];
  const langs = ['ko', 'en', 'zh', 'ja'];
  langs.forEach((lang, i) => {
    const dict = {};
    for (const row of rows) dict[row[0]] = row[i];
    window.TD.i18n.add(lang, dict);
  });
})();

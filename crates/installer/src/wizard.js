(() => {
  'use strict';
  const $ = id => document.getElementById(id);
  const words = {
    subtitle: ['Windows용 빠르고 안전한 원격 데스크톱','Fast, secure remote desktop for Windows','快速、安全的 Windows 远程桌面','Windows 用リモートデスクトップ'],
    locale: ['언어 선택','Language','语言','言語'],
    requirement: ['Tailscale 필요','Needs Tailscale','需要 Tailscale','Tailscale 必須'],
    guide: ['연결할 두 PC에 Tailscale을 설치하고 같은 Tailnet에 로그인하세요.','Install Tailscale on both PCs and sign in to the same tailnet.','请在两台电脑上安装 Tailscale，并登录同一个 Tailnet。','両方の PC に Tailscale をインストールし、同じ Tailnet にログインしてください。'],
    // The same words as tndConsentCheck and tndConsentInfo of the NSIS page.
    consent: ['서비스의 Ctrl+Alt+Delete 요청 허용','Allow services to request Ctrl+Alt+Delete','允许服务请求 Ctrl+Alt+Delete','サービスによる Ctrl+Alt+Delete の要求を許可する'],
    recommended: ['권장','Recommended','推荐','推奨'],
    permission: [
      '시스템 정책이 바뀌어 다른 앱을 포함한 이 PC의 모든 Windows 서비스에 적용됩니다.',
      'Changes a Windows policy for all services on this PC, including services from other apps.',
      '将更改 Windows 系统策略，对此电脑上的所有服务生效，包括其他应用的服务。',
      'Windows のシステムポリシーが変更され、他のアプリを含め、この PC のすべてのサービスに適用されます。'
    ],
    uac: [
      'UAC 화면 원격 조작은 Ctrl+Alt+Delete 허용 여부와 관계없이 기본으로 꺼져 있습니다. 설치한 뒤 설정에서 켤 수 있습니다.',
      'Remote control of UAC prompts is off by default, whether or not you allow Ctrl+Alt+Delete. You can turn it on in Settings after setup.',
      '无论是否允许 Ctrl+Alt+Delete，对 UAC 提示的远程控制都默认关闭。安装后可在设置中开启。',
      'UAC 画面の遠隔操作は、Ctrl+Alt+Delete の許可に関係なく既定でオフです。インストール後に設定でオンにできます。'
    ],
    shortcut: ['바탕 화면 바로 가기 만들기','Create a desktop shortcut','创建桌面快捷方式','デスクトップにショートカットを作成'],
    autoLaunch: ['설치 완료 후 TailnetDesk 자동 실행','Launch TailnetDesk after setup','安装完成后自动启动 TailnetDesk','インストール後に TailnetDesk を自動起動'],
    fixed: ['고정 경로','Fixed path','固定安全路径','固定パス'],
    explanation: ['시스템 서비스 보호를 위한 고정 경로입니다.','Fixed location to protect the system service.','为保护系统服务，安装位置不可更改。','システムサービス保護のため、場所は固定です。'],
    license: ['라이선스 (GPL-3.0)','License (GPL-3.0)','许可证 (GPL-3.0)','ライセンス (GPL-3.0)'],
    terms: [
      'TailnetDesk는 GNU GPL 버전 3에 따라 자유롭게 사용하고 수정할 수 있습니다. 배포 시 같은 라이선스와 저작권 표시를 유지하고 해당 소스 코드를 제공해야 합니다. 법률이 허용하는 범위에서 보증 없이 제공됩니다.',
      'You may use and modify TailnetDesk under GNU GPL version 3. When distributing it, keep the license and copyright notices and provide the corresponding source code. No warranty applies where permitted by law.',
      'TailnetDesk 遵循 GNU GPL 第 3 版。您可以自由使用和修改本软件。分发时须保留相同的许可证和版权声明，并提供相应的源代码。在法律允许的范围内，本软件不提供担保。',
      'TailnetDesk は GNU GPL バージョン 3 の下で自由に使用、変更できます。再配布時は同じライセンスと著作権表示を維持し、対応するソースコードを提供してください。法令で認められる範囲で無保証です。'
    ],
    back: ['뒤로','Back','返回','戻る'],
    close: ['닫기','Close','关闭','閉じる'],
    install: ['설치','Install','安装','インストール'],
    verify: ['설치 파일 검증 중…','Verifying installer…','正在验证安装文件…','インストーラーを検証中…'],
    installing: ['TailnetDesk 설치 중…','Installing TailnetDesk…','正在安装 TailnetDesk…','TailnetDesk をインストール中…'],
    service: ['서비스 등록 중…','Registering the service…','正在注册服务…','サービスを登録中…'],
    wait: ['설치가 끝날 때까지 잠시 기다려 주세요.','Please wait while setup finishes.','请等待安装完成。','インストールが完了するまでお待ちください。'],
    done: ['설치 완료','Installation complete','安装完成','インストール完了'],
    ready: ['이제 TailnetDesk를 사용할 수 있습니다.','TailnetDesk is ready to use.','现在可以使用 TailnetDesk。','TailnetDesk を使用できます。'],
    pending: ['설치 보류 (조치 필요)','Setup pending (action needed)','安装挂起（需要操作）','インストール保留（要対応）'],
    reboot: [
      '서비스 제거가 보류 중입니다. 작업 관리자·서비스(services.msc) 등 관리 도구를 닫고 다시 시도하세요. 계속 반복될 때만 Windows를 다시 시작하세요.',
      'Service removal is pending. Close Task Manager, Services (services.msc), and other admin tools, then try again. Restart Windows only if this keeps happening.',
      '服务移除处于挂起状态。请关闭任务管理器、服务 (services.msc) 等管理工具后重试。仅在持续出现时重启 Windows。',
      'サービスの削除が保留中です。タスク マネージャーやサービス (services.msc) などの管理ツールを閉じて再試行してください。繰り返す場合のみ Windows を再起動してください。'
    ],
    holders: ['점유 중','In use by','占用进程','使用中のプロセス'],
    launch: ['TailnetDesk 실행','Launch TailnetDesk','启动 TailnetDesk','TailnetDesk を起動'],
    launchFailed: ['앱 실행 실패','Could not launch the app','无法启动应用','アプリを起動できません'],
    launchError: ['시작 메뉴에서 TailnetDesk를 실행하세요.','Open TailnetDesk from the Start menu.','请从开始菜单启动 TailnetDesk。','スタートメニューから TailnetDesk を起動してください。'],
    retry: ['다시 시도','Try again','重试','再試行'],
    error: ['설치 실패','Installation failed','安装失败','インストール失敗'],
    locked: [
      '다른 프로그램이 TailnetDesk 파일을 사용 중입니다. 사용 중인 프로그램을 닫고 다시 시도하세요.',
      'Another program is using TailnetDesk files. Close the program using them and try again.',
      '其他程序正在占用 TailnetDesk 文件。请关闭占用程序后重试。',
      '他のプログラムが TailnetDesk のファイルを使用中です。該当するプログラムを閉じて再試行してください。'
    ],
    otherSession: [
      '다른 Windows 사용자 세션에서 TailnetDesk를 사용 중입니다. 해당 세션에서 앱을 종료한 뒤 다시 시도하세요.',
      'TailnetDesk is in use in another Windows user session. Close the app in that session and try again.',
      '另一个 Windows 用户会话正在使用 TailnetDesk。请在该会话中退出应用后重试。',
      '別の Windows ユーザー セッションで TailnetDesk を使用中です。そのセッションでアプリを終了して再試行してください。'
    ],
    serviceStopTimeout: [
      'TailnetDesk 서비스 종료 대기 시간이 초과되었거나 다른 설치가 진행 중입니다. 잠시 후 다시 시도하세요.',
      'Timed out waiting for the TailnetDesk service to stop, or another setup is running. Wait a moment and try again.',
      '等待 TailnetDesk 服务停止超时，或有另一项安装正在进行。请稍后重试。',
      'TailnetDesk サービスの停止がタイムアウトしたか、別のセットアップが実行中です。しばらくしてから再試行してください。'
    ],
    serviceBackupError: [
      '앱 또는 서비스 파일을 복구하지 못했습니다. 백업을 지우지 말고 TailnetDesk와 관리 도구를 닫은 뒤 다시 시도하세요.',
      'Setup could not recover the app or service files. Keep the backups, close TailnetDesk and management tools, then try again.',
      '无法恢复应用或服务文件。请保留备份，关闭 TailnetDesk 和管理工具后重试。',
      'アプリまたはサービスのファイルを復旧できませんでした。バックアップは削除せず、TailnetDesk と管理ツールを閉じて再試行してください。'
    ],
    guiHashMismatch: [
      '설치할 파일을 확인하지 못했습니다. TailnetDesk를 닫고 다시 시도하세요. 계속 실패하면 설치 파일을 다시 받으세요.',
      'Setup could not verify the files. Close TailnetDesk and try again. If this continues, download a new copy of the installer.',
      '无法验证安装文件。请关闭 TailnetDesk 后重试。如果仍然失败，请重新下载安装程序。',
      'インストールするファイルを検証できませんでした。TailnetDesk を閉じて再試行し、解決しない場合はインストーラーを再度ダウンロードしてください。'
    ],
    accessError: [
      '접근 권한, 보안 정책 또는 설치 경로 검증에 실패했습니다. 관리자 권한과 보안 소프트웨어 설정을 확인한 뒤 다시 시도하세요.',
      'Permission, security policy, or install path verification failed. Check administrator rights and security software, then try again.',
      '权限、安全策略或安装路径验证失败。请检查管理员权限和安全软件设置后重试。',
      'アクセス権、セキュリティ ポリシー、またはインストール先の検証に失敗しました。管理者権限とセキュリティ ソフトを確認して再試行してください。'
    ],
    newerInstalled: [
      '더 새로운 버전의 TailnetDesk가 이미 설치되어 있습니다. 바꾼 것은 없으니 그대로 사용하세요.',
      'A newer version of TailnetDesk is already installed. Nothing was changed, so keep using it.',
      '已安装更新版本的 TailnetDesk。未做任何更改，请继续使用。',
      'より新しいバージョンの TailnetDesk がインストール済みです。何も変更していません。そのままお使いください。'
    ],
    msiInstalled: [
      'TailnetDesk MSI 버전이 설치되어 있습니다. 교체하려면 Windows 설정에서 MSI 버전을 제거한 뒤 다시 시도하세요.',
      'The MSI version of TailnetDesk is still installed. To replace it, uninstall it in Windows Settings, then try again.',
      '已安装 MSI 版 TailnetDesk。如需替换，请先在 Windows 设置中卸载 MSI 版，然后重试。',
      'TailnetDesk の MSI 版がインストールされています。置き換えるには、Windows の設定で MSI 版をアンインストールしてから再試行してください。'
    ],
    missing: ['설치 파일이 포함되지 않았습니다. 정식 설치기를 사용하세요.','No installer is embedded. Use the full setup package.','缺少安装文件，请使用完整安装包。','インストールファイルがありません。完全版をご利用ください。'],
    integrity: ['설치 파일이 손상되었습니다. 다시 다운로드하세요.','The installer is damaged. Download a new copy.','安装文件已损坏，请重新下载。','ファイルが破損しています。再度ダウンロードしてください。'],
    extract: ['임시 폴더의 쓰기 권한과 여유 공간을 확인하세요.','Check temporary folder permissions and disk space.','请检查临时文件夹权限和可用空间。','一時フォルダーの権限と空き容量を確認してください。'],
    startError: ['설치 파일을 실행할 수 없습니다.','The installer could not start.','无法运行安装程序。','インストーラーを実行できません。'],
    failed: ['설치가 중단되었습니다. 실행 중인 앱을 닫고 다시 시도하세요.','Setup stopped. Close running apps and try again.','安装已中断。请关闭运行中的应用并重试。','インストールが中断されました。アプリを閉じて再試行してください。']
  };
  let lang = __LANG__;
  const version = __VERSION__;
  const path = __PATH__;
  const t = key => words[key][['ko','en','zh','ja'].indexOf(lang)];
  const send = (action, options={}) => window.ipc.postMessage(JSON.stringify({action, ...options}));
  const langs = [...$('languages').querySelectorAll('button')];
  const progress = {verify: 20, installing: 58, service: 88};
  let stage = 'choices', code = 0, diag = '', autoLaunchTimer = null, launchSent = false;

  function cancelAutoLaunch() {
    if (autoLaunchTimer !== null) {
      clearTimeout(autoLaunchTimer);
      autoLaunchTimer = null;
    }
  }

  function triggerLaunch() {
    if (launchSent || stage !== 'done') return;
    cancelAutoLaunch();
    launchSent = true;
    $('primary').disabled = true;
    send('launch');
  }

  function syncDpi() {
    // Some WebView2 hosts report the physical client size instead of CSS pixels. On a low screen the window is smaller.
    document.documentElement.style.setProperty('zoom', Math.abs(window.innerWidth - 480) > 4 || Math.abs(window.innerHeight - 424) > 4
      ? String(Math.min(window.innerWidth / 480, window.innerHeight / 424))
      : '');
  }
  syncDpi();
  window.addEventListener('resize', syncDpi);

  function showGuide(open) {
    $('guide').hidden = !open;
    $('req-chip').setAttribute('aria-expanded', String(open));
  }

  function render() {
    showGuide(false);
    document.documentElement.lang = lang === 'zh' ? 'zh-CN' : lang;
    document.querySelectorAll('[data-t]').forEach(el => { el.textContent = t(el.dataset.t); });
    $('ver-chip').textContent = 'v' + version;
    $('directory').textContent = $('directory').title = path;
    $('consent').closest('label').title = t('permission');
    $('fixed').title = t('explanation');
    $('languages').setAttribute('aria-label', t('locale'));
    $('dismiss').title = t('close');
    $('dismiss').setAttribute('aria-label', t('close'));
    $('licenseLink').setAttribute('aria-label', t('license'));
    langs.forEach(b => b.setAttribute('aria-pressed', String(b.lang === lang)));

    const options = stage === 'choices', license = stage === 'license';
    const success = stage === 'done';
    const pending = stage === 'reboot';
    const busy = !!progress[stage];
    document.body.dataset.mood = options || license ? 'ready' : busy ? 'busy' : success ? 'done' : pending ? 'warn' : 'error';
    $('choices').hidden = $('meta').hidden = !options;
    $('license').hidden = $('back').hidden = !license;
    $('status').hidden = options || license;
    $('dismiss').disabled = busy;
    $('close').hidden = options || license || busy;
    // Trying again cannot help with these two.
    $('primary').hidden = busy || license || ['launchError','newerInstalled'].includes(stage);
    $('primary').disabled = launchSent;
    $('primary').textContent = t(options ? 'install' : success ? 'launch' : 'retry');
    $('track').hidden = !busy;
    $('done-badge').toggleAttribute('hidden', !success);
    if (options || license) return;
    if (busy) {
      $('track').setAttribute('aria-valuenow', progress[stage]);
      $('percent').textContent = progress[stage] + '%';
      $('fill').style.setProperty('width', progress[stage] + '%');
    }
    const detailKey = busy ? 'wait' : success ? 'ready' : words[stage] ? stage : 'failed';
    $('headline').textContent = t(busy ? stage : success ? 'done' : pending ? 'pending' : stage === 'launchError' ? 'launchFailed' : 'error');
    $('detail').textContent = t(detailKey) + (!success && !busy && code ? ' (' + code + ')' : '');
    const showDiag = !busy && !success && diag.length > 0;
    $('diag').hidden = !showDiag;
    $('diag').textContent = showDiag ? t('holders') + ': ' + diag : '';
  }

  window.setupUpdate = (next, status = 0, diagText = '') => {
    cancelAutoLaunch();
    launchSent = false;
    stage = next === 'cancelled' ? 'choices' : next;
    code = next === 'cancelled' ? 0 : status;
    diag = next === 'cancelled' ? '' : (typeof diagText === 'string' ? diagText.trim() : '');
    render();
    if (!progress[stage]) ($('primary').hidden ? $('close') : $('primary')).focus();
    if (stage === 'done' && $('autoLaunch').checked) {
      autoLaunchTimer = setTimeout(() => {
        autoLaunchTimer = null;
        if ($('autoLaunch').checked) triggerLaunch();
      }, 450);
    }
  };
  $('primary').onclick = () => {
    if ($('primary').hidden || $('primary').disabled) return;
    cancelAutoLaunch();
    if (stage === 'done') { triggerLaunch(); return; }
    window.setupUpdate('verify');
    send('install', {optIn: $('consent').checked, desktopShortcut: $('shortcut').checked});
  };
  $('licenseLink').onclick = () => { stage = 'license'; render(); $('back').focus(); };
  $('back').onclick = () => { stage = 'choices'; render(); $('licenseLink').focus(); };
  $('dismiss').onclick = $('close').onclick = () => { cancelAutoLaunch(); if (!progress[stage]) send('close'); };
  langs.forEach(b => b.onclick = () => { lang = b.lang; render(); });
  $('req-chip').onmouseenter = $('req-chip').onfocus = () => showGuide(true);
  $('req-chip').onmouseleave = $('req-chip').onblur = () => showGuide(false);
  $('req-chip').onclick = () => showGuide(true);
  document.addEventListener('mousedown', e => {
    if (e.button === 0 && e.target.closest('[data-drag]') && !e.target.closest('button,#languages')) send('drag');
  });
  document.addEventListener('keydown', e => {
    if (e.key === 'Escape') {
      if (!$('guide').hidden) showGuide(false);
      else if (stage === 'license') $('back').click();
      else if (!progress[stage]) send('close');
    }
    if (langs.includes(e.target) && ['ArrowLeft','ArrowRight'].includes(e.key)) {
      e.preventDefault();
      langs[(langs.indexOf(e.target) + (e.key === 'ArrowLeft' ? 3 : 1)) % 4].focus();
    }
  });
  render();
})();

(() => {
  'use strict';
  const $ = id => document.getElementById(id);
  const words = {
    subtitle: ['Windows용 빠르고 안전한 원격 데스크톱','Fast, secure remote desktop for Windows','快速、安全的 Windows 远程桌面','Windows 用リモートデスクトップ'],
    locale: ['언어 선택','Language','语言','言語'],
    requirement: ['Tailscale 필요','Needs Tailscale','需要 Tailscale','Tailscale 必須'],
    guide: ['연결할 두 PC에 Tailscale을 설치하고 같은 Tailnet에 로그인하세요.','Install Tailscale on both PCs and sign in to the same tailnet.','请在两台电脑上安装 Tailscale，并登录同一个 Tailnet。','両方の PC に Tailscale をインストールし、同じ Tailnet にログインしてください。'],
    consent: ['원격 Ctrl+Alt+Del 전송 허용','Allow remote Ctrl+Alt+Del','允许远程发送 Ctrl+Alt+Del','Ctrl+Alt+Del 送信を許可'],
    recommended: ['권장','Recommended','推荐','推奨'],
    permission: ['원격 제어 중 Ctrl+Alt+Del(SAS) 전송을 허용합니다. UAC 제어는 설치 후 설정에서 켜거나 끌 수 있습니다.','Allow sending Ctrl+Alt+Del (SAS) remotely. UAC control is on by default and configurable in Settings.','允许远程发送 Ctrl+Alt+Del (SAS)。UAC 远程控制默认开启，可在设置中开关。','リモート操作中に Ctrl+Alt+Del (SAS) を送信できます。UAC 操作は設定から変更できます。'],
    shortcut: ['바탕 화면 바로 가기 만들기','Create a desktop shortcut','创建桌面快捷方式','デスクトップにショートカットを作成'],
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
    reboot: ['설치를 마치려면 Windows를 다시 시작하세요.','Restart Windows to finish setup.','请重启 Windows 以完成安装。','Windows を再起動してインストールを完了してください。'],
    launch: ['TailnetDesk 실행','Launch TailnetDesk','启动 TailnetDesk','TailnetDesk を起動'],
    launchFailed: ['앱 실행 실패','Could not launch the app','无法启动应用','アプリを起動できません'],
    launchError: ['시작 메뉴에서 TailnetDesk를 실행하세요.','Open TailnetDesk from the Start menu.','请从开始菜单启动 TailnetDesk。','スタートメニューから TailnetDesk を起動してください。'],
    retry: ['다시 시도','Try again','重试','再試行'],
    error: ['설치 실패','Installation failed','安装失败','インストール失敗'],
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
  let stage = 'choices', code = 0;

  function syncDpi() {
    // Some WebView2 hosts report the physical client size instead of CSS pixels.
    document.documentElement.style.setProperty('zoom', window.innerWidth > 484 || window.innerHeight > 340
      ? String(Math.min(window.innerWidth / 480, window.innerHeight / 336))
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
    const success = stage === 'done' || stage === 'reboot';
    const busy = !!progress[stage];
    document.body.dataset.mood = options || license ? 'ready' : busy ? 'busy' : success ? 'done' : 'error';
    $('choices').hidden = $('meta').hidden = !options;
    $('license').hidden = $('back').hidden = !license;
    $('status').hidden = options || license;
    $('dismiss').disabled = busy;
    $('close').hidden = options || license || busy;
    $('primary').hidden = busy || license || stage === 'reboot' || stage === 'launchError';
    $('primary').textContent = t(options ? 'install' : success ? 'launch' : 'retry');
    $('track').hidden = !busy;
    if (options || license) return;
    if (busy) {
      $('track').setAttribute('aria-valuenow', progress[stage]);
      $('percent').textContent = progress[stage] + '%';
      $('fill').style.setProperty('width', progress[stage] + '%');
    }
    $('headline').textContent = t(busy ? stage : success ? 'done' : stage === 'launchError' ? 'launchFailed' : 'error');
    $('detail').textContent = t(busy ? 'wait' : stage === 'done' ? 'ready' : stage) +
      (!success && !busy && code ? ' (' + code + ')' : '');
  }

  window.setupUpdate = (next, status = 0) => {
    stage = next === 'cancelled' ? 'choices' : next;
    code = next === 'cancelled' ? 0 : status;
    render();
    if (!progress[stage]) ($('primary').hidden ? $('close') : $('primary')).focus();
  };
  $('primary').onclick = () => {
    if ($('primary').hidden) return;
    if (stage === 'done') { send('launch'); return; }
    window.setupUpdate('verify');
    send('install', {optIn: $('consent').checked, desktopShortcut: $('shortcut').checked});
  };
  $('licenseLink').onclick = () => { stage = 'license'; render(); $('back').focus(); };
  $('back').onclick = () => { stage = 'choices'; render(); $('licenseLink').focus(); };
  $('dismiss').onclick = $('close').onclick = () => { if (!progress[stage]) send('close'); };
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

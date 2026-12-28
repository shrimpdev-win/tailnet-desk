//! The few sentences that Windows shows for the app: the tray and native prompts.
//! Everything else is translated in the web UI.
use windows::{
    core::PWSTR,
    Win32::Globalization::{GetUserPreferredUILanguages, MUI_LANGUAGE_NAME},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lang {
    Ko,
    En,
    Zh,
    Ja,
}

impl Lang {
    /// The saved choice, or the language that Windows itself uses.
    pub(crate) fn of(preference: &str) -> Self {
        Self::resolve(preference, system_languages)
    }

    // The same rules as `systemLang` in ui/scripts/i18n.js.
    fn resolve(preference: &str, system: impl FnOnce() -> Vec<String>) -> Self {
        Self::known(preference)
            .or_else(|| system().iter().find_map(|tag| Self::known(tag)))
            .unwrap_or(Self::En)
    }

    fn known(tag: &str) -> Option<Self> {
        let tag = tag.to_ascii_lowercase();
        [
            ("ko", Self::Ko),
            ("zh", Self::Zh),
            ("ja", Self::Ja),
            ("en", Self::En),
        ]
        .into_iter()
        .find_map(|(prefix, lang)| tag.starts_with(prefix).then_some(lang))
    }

    /// Picks one of the translations, given in the order ko, en, zh, ja.
    pub(crate) fn pick(self, texts: [&'static str; 4]) -> &'static str {
        texts[self as usize]
    }
}

fn system_languages() -> Vec<String> {
    let (mut count, mut length) = (0, 0);
    // SAFETY: The first call only asks for the length. The second one writes at
    // most `length` characters into a buffer of that size.
    unsafe {
        if GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, PWSTR::null(), &mut length)
            .is_err()
        {
            return Vec::new();
        }
        let mut names = vec![0u16; length as usize];
        let buffer = PWSTR(names.as_mut_ptr());
        if GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, buffer, &mut length).is_err()
        {
            return Vec::new();
        }
        names
            .split(|c| *c == 0)
            .filter(|name| !name.is_empty())
            .map(String::from_utf16_lossy)
            .collect()
    }
}

pub(crate) const OPEN: [&str; 4] = ["창 열기", "Open", "打开窗口", "ウィンドウを開く"];
pub(crate) const EXIT: [&str; 4] = ["종료", "Exit", "退出", "終了"];
pub(crate) const PAUSE: [&str; 4] = [
    "화면 공유 일시 중지",
    "Pause screen sharing",
    "暂停屏幕共享",
    "画面共有を一時停止",
];
pub(crate) const RESUME: [&str; 4] = [
    "화면 공유 다시 시작",
    "Resume screen sharing",
    "恢复屏幕共享",
    "画面共有を再開",
];
pub(crate) const HOSTING_ON: [&str; 4] = [
    "원격 허용 켜짐 · 끄기",
    "Remote access on · Turn off",
    "远程访问已开启 · 关闭",
    "リモート許可オン · オフにする",
];
pub(crate) const HOSTING_OFF: [&str; 4] = [
    "원격 허용 꺼짐",
    "Remote access off",
    "远程访问已关闭",
    "リモート許可オフ",
];
pub(crate) const RECONNECTING: [&str; 4] = [
    "재연결 대기",
    "Waiting to reconnect",
    "等待重新连接",
    "再接続待ち",
];
pub(crate) const CONTROLLED: [&str; 4] = [
    "원격 제어 중",
    "Being controlled",
    "正在被远程控制",
    "リモート操作中",
];
pub(crate) const VIEWED: [&str; 4] = [
    "원격으로 보는 중",
    "Being viewed",
    "正在被远程查看",
    "リモート表示中",
];
pub(crate) const NO_DIAGNOSTICS: [&str; 4] = [
    "기록된 진단 항목이 없습니다.",
    "No diagnostic entries recorded.",
    "没有已记录的诊断条目。",
    "記録された診断項目はありません。",
];
pub(crate) const UNCHECKED: [&str; 4] = [
    "연결 상태를 확인할 수 없음",
    "Connection can’t be checked",
    "无法确认连接状态",
    "接続状態を確認できません",
];
/// Without a name: somebody else may be connected by now.
pub(crate) const END_REMOTE: [&str; 4] = [
    "원격 연결 끊기",
    "End the remote connection",
    "断开远程连接",
    "リモート接続を切断",
];
pub(crate) const TURN_OFF: [&str; 4] = [
    "원격 허용 끄기",
    "Turn off remote access",
    "关闭远程访问",
    "リモート許可をオフにする",
];
pub(crate) const HIDDEN: [&str; 4] = ["화면 가림", "Screen hidden", "屏幕已隐藏", "画面非表示"];
pub(crate) const DISCONNECT: [&str; 4] = ["끊기", "Disconnect", "断开连接", "切断"];
pub(crate) const RECEIVING: [&str; 4] = [
    "파일 수신 중",
    "Receiving a file",
    "正在接收文件",
    "ファイル受信中",
];
pub(crate) const RUNS_ELSEWHERE: [&str; 4] = [
    "이 Windows 계정으로 로그인한 다른 화면에서 TailnetDesk가 이미 실행 중입니다.\n\n그 화면에서 TailnetDesk를 종료한 뒤 다시 실행하세요.",
    "TailnetDesk is already running in another session of this Windows account.\n\nExit TailnetDesk there, then start it again.",
    "TailnetDesk 已在此 Windows 帐户的另一个登录会话中运行。\n\n请先在那里退出 TailnetDesk，然后重新启动。",
    "この Windows アカウントの別のサインイン画面で TailnetDesk が既に実行されています。\n\nそちらで TailnetDesk を終了してから、もう一度起動してください。",
];
/// The technical reason follows.
pub(crate) const START_FAILED: [&str; 4] = [
    "TailnetDesk를 시작하지 못했습니다.\n\nPC가 바쁜 상태라면 잠시 뒤 다시 실행하세요. 계속 시작되지 않으면 PC를 다시 시작하세요.",
    "TailnetDesk could not start.\n\nIf this PC is busy, wait a moment and start it again. If it still does not start, restart the PC.",
    "无法启动 TailnetDesk。\n\n如果电脑正忙，请稍后再次启动。如果仍然无法启动，请重新启动电脑。",
    "TailnetDesk を起動できませんでした。\n\nPC の負荷が高い場合は、しばらくしてからもう一度起動してください。それでも起動しない場合は、PC を再起動してください。",
];
pub(crate) const HOST_CHECK: [&str; 4] = ["호스트 확인", "Verify host", "确认主机", "ホストの確認"];

/// The question before a PC is trusted for the first time.
pub(crate) fn confirm_fingerprint(lang: Lang, addr: std::net::SocketAddr, print: &str) -> String {
    let print = grouped_fingerprint(print);
    match lang {
        Lang::Ko => format!(
            "호스트 {addr}의 설정 화면에 표시된 SHA-256 지문과 일치합니까?\n\n{print}\n\n직접 확인한 경우에만 예를 선택하세요."
        ),
        Lang::En => format!(
            "Does this match the SHA-256 fingerprint shown in the settings of host {addr}?\n\n{print}\n\nChoose Yes only if you have checked it yourself."
        ),
        Lang::Zh => format!(
            "这与主机 {addr} 设置画面中显示的 SHA-256 指纹一致吗？\n\n{print}\n\n仅在您亲自确认后选择“是”。"
        ),
        Lang::Ja => format!(
            "ホスト {addr} の設定画面に表示された SHA-256 フィンガープリントと一致しますか？\n\n{print}\n\nご自身で確認した場合のみ「はい」を選択してください。"
        ),
    }
}

/// Groups of four, as the settings page of the other PC shows them.
fn grouped_fingerprint(print: &str) -> String {
    let mut out = String::new();
    for (i, c) in print.chars().enumerate() {
        match i {
            0 => {}
            i if i % 32 == 0 => out.push('\n'),
            i if i % 4 == 0 => out.push(' '),
            _ => {}
        }
        out.push(c.to_ascii_uppercase());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_texts_follow_the_language_of_the_app() {
        let system = |tags: &[&str]| tags.iter().map(|t| t.to_string()).collect::<Vec<_>>();
        for (saved, tags, lang) in [
            ("ja", &["ko-KR"][..], Lang::Ja),
            ("system", &["zh-Hans-CN", "en-US"], Lang::Zh),
            ("system", &["de-DE", "ko-KR"], Lang::Ko),
            ("system", &["de-DE"], Lang::En),
            ("system", &[], Lang::En),
        ] {
            assert_eq!(Lang::resolve(saved, || system(tags)), lang);
        }
        assert_eq!(Lang::En.pick(EXIT), "Exit");
        let addr = "100.64.0.1:41730".parse().unwrap();
        for lang in [Lang::Ko, Lang::En, Lang::Zh, Lang::Ja] {
            let text = confirm_fingerprint(lang, addr, &"ab12cd34".repeat(8));
            let line = "AB12 CD34 AB12 CD34 AB12 CD34 AB12 CD34";
            assert!(text.contains("100.64.0.1:41730"));
            assert!(text.contains(&format!("\n{line}\n{line}\n")), "{text}");
        }
        // Whatever this PC reports has to be readable.
        assert!(system_languages().iter().all(|tag| tag.is_ascii()));
    }
}

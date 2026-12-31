#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(any(not(debug_assertions), test))]
const WEBVIEW2_OVERRIDE_VARS: [&str; 5] = [
    "WEBVIEW2_USER_DATA_FOLDER",
    "WEBVIEW2_BROWSER_EXECUTABLE_FOLDER",
    "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS",
    "WEBVIEW2_WAIT_FOR_SCRIPT_DEBUGGER",
    "WEBVIEW2_PIPE_FOR_SCRIPT_DEBUGGER",
];

#[cfg(any(not(debug_assertions), test))]
fn strip_webview2_env() {
    // Do not inherit WebView2 debugger, executable, or profile overrides in release builds.
    for key in WEBVIEW2_OVERRIDE_VARS {
        std::env::remove_var(key);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VddInstallMode {
    Normal,
    InstallVdd,
    InvalidArgs,
}

fn classify_vdd_install_args<I, S>(args: I) -> VddInstallMode
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let args: Vec<_> = args
        .into_iter()
        .skip(1)
        .map(|s| s.as_ref().to_os_string())
        .collect();
    let flag = std::ffi::OsStr::new(tailnet_desk_capture::vdd_control::VDD_INSTALL_ARG);
    if !args.iter().any(|a| a.as_os_str() == flag) {
        return VddInstallMode::Normal;
    }
    if args.len() == 1 {
        VddInstallMode::InstallVdd
    } else {
        VddInstallMode::InvalidArgs
    }
}

fn run_elevated_vdd_install() -> i32 {
    use tailnet_desk_capture::{vdd_control, CaptureError};
    if tailnet_desk_service::secure_dll_search().is_err() {
        return vdd_control::VDD_EXIT_FAILED;
    }
    if !vdd_control::is_process_elevated() {
        return vdd_control::VDD_EXIT_NOT_ELEVATED;
    }
    match vdd_control::install_mtt_vdd_elevated() {
        Ok(_) => vdd_control::VDD_EXIT_OK,
        Err(CaptureError::VddInstallTimeout) => vdd_control::VDD_EXIT_TIMEOUT,
        Err(_) => vdd_control::VDD_EXIT_FAILED,
    }
}

fn main() {
    #[cfg(not(debug_assertions))]
    strip_webview2_env();
    match classify_vdd_install_args(std::env::args_os()) {
        VddInstallMode::Normal => tailnet_desk::run(),
        // Runs before tailnet_desk::run() so single-instance checks and WebView2 never start.
        VddInstallMode::InstallVdd => std::process::exit(run_elevated_vdd_install()),
        VddInstallMode::InvalidArgs => {
            std::process::exit(tailnet_desk_capture::vdd_control::VDD_EXIT_FAILED)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct EnvRestore(Vec<(&'static str, Option<std::ffi::OsString>)>);

    impl Drop for EnvRestore {
        fn drop(&mut self) {
            for (key, value) in &self.0 {
                match value {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    #[test]
    fn strip_webview2_env_removes_all_override_variables() {
        let _restore = EnvRestore(
            WEBVIEW2_OVERRIDE_VARS
                .iter()
                .map(|&key| (key, std::env::var_os(key)))
                .collect(),
        );
        for key in WEBVIEW2_OVERRIDE_VARS {
            std::env::set_var(key, "injected-override");
        }
        strip_webview2_env();
        for key in WEBVIEW2_OVERRIDE_VARS {
            assert!(
                std::env::var_os(key).is_none(),
                "{key} must be removed before WebView2 initialization"
            );
        }
    }

    #[test]
    fn classify_vdd_install_args_accepts_only_exact_flag() {
        assert_eq!(
            classify_vdd_install_args(["tailnet-desk.exe"]),
            VddInstallMode::Normal
        );
        assert_eq!(
            classify_vdd_install_args(["tailnet-desk.exe", "--minimized"]),
            VddInstallMode::Normal
        );
        assert_eq!(
            classify_vdd_install_args(["tailnet-desk.exe", "--install-vdd"]),
            VddInstallMode::InstallVdd
        );
        assert_eq!(
            classify_vdd_install_args(["tailnet-desk.exe", "--install-vdd", "--minimized"]),
            VddInstallMode::InvalidArgs
        );
        assert_eq!(
            classify_vdd_install_args(["tailnet-desk.exe", "--other", "--install-vdd"]),
            VddInstallMode::InvalidArgs
        );
    }
}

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

fn main() {
    #[cfg(not(debug_assertions))]
    strip_webview2_env();
    tailnet_desk::run();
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
}

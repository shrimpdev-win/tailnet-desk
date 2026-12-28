#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod elevation;
mod payload;
mod platform;
mod wizard;

fn restrict_dll_search() -> windows::core::Result<()> {
    use windows::Win32::System::LibraryLoader::{
        SetDefaultDllDirectories, LOAD_LIBRARY_SEARCH_SYSTEM32,
    };
    // SAFETY: Restrict delayed loads before handling either UI or worker arguments.
    unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32) }
}

#[test]
fn system_only_dll_search_is_available() {
    restrict_dll_search().unwrap();
    assert!(platform::system_directory().unwrap().ends_with("System32"));
}

fn main() {
    if restrict_dll_search().is_err() {
        std::process::exit(payload::Failure::Start.code());
    }
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let code = if let Some(result) = payload::headless(&args) {
        result.unwrap_or_else(payload::Failure::code)
    } else {
        // The wizard owns the WebView profile and browser selection.
        // Do not inherit debugging or profile overrides from the caller.
        for key in [
            "WEBVIEW2_USER_DATA_FOLDER",
            "WEBVIEW2_BROWSER_EXECUTABLE_FOLDER",
            "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS",
            "WEBVIEW2_WAIT_FOR_SCRIPT_DEBUGGER",
            "WEBVIEW2_PIPE_FOR_SCRIPT_DEBUGGER",
        ] {
            std::env::remove_var(key);
        }
        wizard::run().unwrap_or_else(|error| {
            platform::unavailable(error.as_ref());
            1603
        })
    };
    std::process::exit(code);
}

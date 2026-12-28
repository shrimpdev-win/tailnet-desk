//! The wizard remains in the caller's session. Only the headless worker requests UAC.
use crate::payload::{Failure, Options};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use windows::{
    core::{w, HSTRING, PCWSTR},
    Win32::{
        Foundation::{ERROR_CANCELLED, HANDLE, RPC_E_CHANGED_MODE, WAIT_OBJECT_0, WAIT_TIMEOUT},
        System::{
            Com::{
                CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
            },
            Threading::{GetExitCodeProcess, WaitForSingleObject},
        },
        UI::{
            Shell::{
                ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS,
                SHELLEXECUTEINFOW,
            },
            WindowsAndMessaging::SW_HIDE,
        },
    },
};

pub fn start(options: Options) -> Result<Option<OwnedHandle>, Failure> {
    let exe = std::env::current_exe().map_err(|_| Failure::Start)?;
    let exe = HSTRING::from(exe.as_os_str());
    let parameters = HSTRING::from(options.worker_args());
    let directory = crate::platform::system_directory().map_err(|_| Failure::Start)?;
    let directory = HSTRING::from(directory.as_os_str());
    let mut launch = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(exe.as_ptr()),
        lpDirectory: PCWSTR(directory.as_ptr()),
        lpParameters: PCWSTR(parameters.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    // SAFETY: All strings outlive the synchronous call. Balance COM initialization
    // only when CoInitializeEx succeeded on this thread (never on RPC_E_CHANGED_MODE).
    let result = unsafe {
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        let needs_uninit = if hr == RPC_E_CHANGED_MODE {
            false
        } else {
            hr.ok().map_err(|_| Failure::Start)?;
            true
        };
        let result = ShellExecuteExW(&mut launch);
        if needs_uninit {
            CoUninitialize();
        }
        result
    };
    match result {
        Err(e) if e.code() == ERROR_CANCELLED.to_hresult() => Ok(None),
        Err(_) => Err(Failure::Start),
        Ok(()) if launch.hProcess.is_invalid() => Err(Failure::Start),
        // SAFETY: SEE_MASK_NOCLOSEPROCESS transfers ownership to us exactly once.
        Ok(()) => Ok(Some(unsafe {
            OwnedHandle::from_raw_handle(launch.hProcess.0)
        })),
    }
}

pub fn try_exit(process: &impl AsRawHandle) -> Result<Option<i32>, Failure> {
    let handle = HANDLE(process.as_raw_handle());
    // SAFETY: The process is borrowed for both calls. Check for termination
    // first so a legitimate child exit code of STILL_ACTIVE is preserved.
    unsafe {
        match WaitForSingleObject(handle, 100) {
            WAIT_TIMEOUT => Ok(None),
            WAIT_OBJECT_0 => {
                let mut code = 0;
                GetExitCodeProcess(handle, &mut code).map_err(|_| Failure::Wait)?;
                Ok(Some(code as i32))
            }
            _ => Err(Failure::Wait),
        }
    }
}

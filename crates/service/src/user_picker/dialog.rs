use super::{cancel, console, local_path, user_sid, Checked, UNAVAILABLE};
use std::{
    os::windows::io::{FromRawHandle, OwnedHandle},
    path::PathBuf,
};
use windows::{
    core::{Interface, HRESULT, HSTRING},
    Win32::{
        Foundation::{BOOL, ERROR_CANCELLED, ERROR_NO_TOKEN, HANDLE, HWND},
        Globalization::GetUserDefaultUILanguage,
        Security::{
            CheckTokenMembership, CreateWellKnownSid, WinBuiltinAdministratorsSid, PSID,
            TOKEN_QUERY,
        },
        System::{
            Com::{
                CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
                CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
            },
            Ole::IOleWindow,
            Threading::{
                GetCurrentProcess, GetCurrentProcessId, GetCurrentThread, GetCurrentThreadId,
                OpenProcessToken, OpenThreadToken,
            },
        },
        UI::{
            Shell::{
                FileOpenDialog, IFileOpenDialog, FOS_ALLOWMULTISELECT, FOS_DONTADDTORECENT,
                FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR, FOS_NODEREFERENCELINKS,
                FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
            },
            WindowsAndMessaging::{GetWindowThreadProcessId, PostMessageW, WM_CLOSE},
        },
    },
};

fn require_user(session: u32) -> Checked<()> {
    if !console(session) {
        return Err(UNAVAILABLE);
    }
    let mut token = HANDLE::default();
    let mut admin = [0u32; 17];
    let mut size = size_of_val(&admin) as u32;
    let sid = PSID(admin.as_mut_ptr().cast());
    let mut member = BOOL::default();
    // SAFETY: Successful token queries transfer one handle each. With no thread
    // impersonation, membership is checked against this process's primary token.
    unsafe {
        match OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, true, &mut token) {
            Ok(()) => {
                drop(OwnedHandle::from_raw_handle(token.0));
                return Err(UNAVAILABLE);
            }
            Err(error) if error.code() == ERROR_NO_TOKEN.to_hresult() => {}
            Err(_) => return Err(UNAVAILABLE),
        }
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).map_err(|_| UNAVAILABLE)?;
        user_sid(&OwnedHandle::from_raw_handle(token.0), session)?;
        CreateWellKnownSid(WinBuiltinAdministratorsSid, None, sid, &mut size)
            .map_err(|_| UNAVAILABLE)?;
        CheckTokenMembership(None, sid, &mut member).map_err(|_| UNAVAILABLE)?;
    }
    (!member.as_bool()).then_some(()).ok_or(UNAVAILABLE)
}

pub(super) fn labels(language: u16) -> (&'static str, &'static str) {
    if language & 0x03ff == 0x12 {
        ("TailnetDesk · 연결한 PC로 파일 보내기", "보내기")
    } else {
        ("TailnetDesk · Send a file to the connected PC", "Send")
    }
}

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: Each successful CoInitializeEx is balanced on this same thread.
        unsafe { CoUninitialize() }
    }
}

fn close_modal(dialog: &IFileOpenDialog) {
    // SAFETY: Only the dialog's STA calls this. Resolve the current window
    // from this exact COM instance on every attempt, never via global lookup.
    unsafe {
        if let Ok(window) = dialog.cast::<IOleWindow>().and_then(|ole| ole.GetWindow()) {
            let mut pid = 0;
            let tid = GetWindowThreadProcessId(window, Some(&mut pid));
            if tid == GetCurrentThreadId()
                && pid == GetCurrentProcessId()
                && PostMessageW(window, WM_CLOSE, None, None).is_ok()
            {
                return;
            }
        }
        // Some shell versions report success here without ending Show.
        // The listener retries until the modal loop actually unwinds.
        let _ = dialog.Close(HRESULT::from_win32(ERROR_CANCELLED.0));
    }
}

pub(super) fn pick(session: u32, request: Option<cancel::Request>) -> Checked<Option<PathBuf>> {
    require_user(session)?;
    // SAFETY: The STA owns all COM objects until they drop before Apartment.
    // Only the selected filesystem item's string is copied out of the dialog.
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED)
            .ok()
            .map_err(|_| UNAVAILABLE)?;
        let _apartment = Apartment;
        let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)
            .map_err(|_| UNAVAILABLE)?;
        let options = (dialog.GetOptions().map_err(|_| UNAVAILABLE)?
            & !(FOS_ALLOWMULTISELECT | FOS_PICKFOLDERS))
            | FOS_FORCEFILESYSTEM
            | FOS_FILEMUSTEXIST
            | FOS_PATHMUSTEXIST
            | FOS_NOCHANGEDIR
            | FOS_DONTADDTORECENT
            | FOS_NODEREFERENCELINKS;
        let (title, confirm) = labels(GetUserDefaultUILanguage());
        dialog.SetOptions(options).map_err(|_| UNAVAILABLE)?;
        dialog
            .SetTitle(&HSTRING::from(title))
            .map_err(|_| UNAVAILABLE)?;
        dialog
            .SetOkButtonLabel(&HSTRING::from(confirm))
            .map_err(|_| UNAVAILABLE)?;
        let listener = request
            .as_ref()
            .map(|request| {
                let modal = dialog.clone();
                request.listen(move || close_modal(&modal))
            })
            .transpose()?;
        if request.as_ref().is_some_and(cancel::Request::cancelled) {
            return Ok(None);
        }
        if !console(session) {
            return Err(UNAVAILABLE);
        }
        if let Err(error) = dialog.Show(HWND::default()) {
            return if error.code() == HRESULT::from_win32(ERROR_CANCELLED.0) {
                Ok(None)
            } else {
                Err(UNAVAILABLE)
            };
        }
        drop(listener);
        if request.as_ref().is_some_and(cancel::Request::cancelled) {
            return Ok(None);
        }
        require_user(session)?;
        let item = dialog.GetResult().map_err(|_| UNAVAILABLE)?;
        let raw = item
            .GetDisplayName(SIGDN_FILESYSPATH)
            .map_err(|_| UNAVAILABLE)?;
        let text = raw.to_string();
        CoTaskMemFree(Some(raw.0.cast()));
        local_path(text.map_err(|_| UNAVAILABLE)?).map(Some)
    }
}

//! Single-file selection on an unlocked console. A privileged host worker can
//! launch a picker, but only the interactive user's process may load the UI.
mod cancel;
mod dialog;
mod process;

use crate::{
    console_desktop, current_session, live_console, query_active_console_session_id,
    worker_ipc::{connect_worker_pipe, send_worker_message, validate_worker_nonce},
    DesktopKind,
};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    os::windows::io::{AsRawHandle, OwnedHandle},
    path::{Component, PathBuf, Prefix},
    sync::{atomic::AtomicBool, Arc},
    time::Duration,
};
use windows::Win32::{
    Foundation::{LocalFree, HANDLE, HLOCAL},
    Security::{
        Authorization::{ConvertSidToStringSidW, GetSecurityInfo, SE_KERNEL_OBJECT},
        GetTokenInformation, IsWellKnownSid, TokenElevation, TokenSessionId, TokenUser,
        WinLocalSystemSid, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, TOKEN_ELEVATION,
        TOKEN_USER,
    },
    System::Pipes::GetNamedPipeServerSessionId,
};

const UNAVAILABLE: &str = "File picker unavailable";
const START_TIMEOUT: Duration = Duration::from_secs(5);
type Checked<T> = Result<T, &'static str>;

// Never derive Debug for the path-bearing reply, even for the local pipe.
#[derive(Deserialize, Serialize)]
enum Reply {
    Selected(String),
    Cancelled,
    Failed,
}

impl Reply {
    fn selection(self) -> Checked<Option<PathBuf>> {
        match self {
            Self::Selected(path) => local_path(path).map(Some),
            Self::Cancelled => Ok(None),
            Self::Failed => Err(UNAVAILABLE),
        }
    }
}

// No file access here. The transfer engine must still open and validate the
// selected source under the original user token before consuming it.
fn local_path(text: String) -> Checked<PathBuf> {
    if text.contains('\0') || text.encode_utf16().count() >= 32768 {
        return Err(UNAVAILABLE);
    }
    let path = PathBuf::from(text);
    let mut parts = path.components();
    if !matches!(parts.next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
        || parts.next() != Some(Component::RootDir)
        || path.file_name().is_none()
        || !parts.all(|p| matches!(p, Component::Normal(s) if !s.to_string_lossy().contains(':')))
    {
        return Err(UNAVAILABLE);
    }
    Ok(path)
}

fn raw(handle: &impl AsRawHandle) -> HANDLE {
    HANDLE(handle.as_raw_handle())
}

fn console(session: u32) -> bool {
    current_session() == Some(session)
        && query_active_console_session_id() == session
        && console_desktop() == DesktopKind::Default
}

fn active_session() -> Checked<u32> {
    let session = query_active_console_session_id();
    (live_console(session) && console(session))
        .then_some(session)
        .ok_or(UNAVAILABLE)
}

fn executable() -> Checked<PathBuf> {
    let installed = tailnet_desk_tailnet::installed_service_path().map_err(|_| UNAVAILABLE)?;
    let current = std::env::current_exe().map_err(|_| UNAVAILABLE)?;
    if !current
        .as_os_str()
        .eq_ignore_ascii_case(installed.as_os_str())
    {
        return Err(UNAVAILABLE);
    }
    Ok(installed)
}

fn user_sid(token: &OwnedHandle, session: u32) -> Checked<String> {
    let mut len = 0;
    let mut elevation = TOKEN_ELEVATION::default();
    let mut id = 0u32;
    let mut storage = [0usize; 64];
    // SAFETY: The token is borrowed for all three queries. Fixed-size query
    // lengths are checked. The aligned TOKEN_USER and its SID share storage.
    unsafe {
        GetTokenInformation(
            raw(token),
            TokenElevation,
            Some(std::ptr::addr_of_mut!(elevation).cast()),
            size_of_val(&elevation) as u32,
            &mut len,
        )
        .map_err(|_| UNAVAILABLE)?;
        if len as usize != size_of_val(&elevation) || elevation.TokenIsElevated != 0 {
            return Err(UNAVAILABLE);
        }
        GetTokenInformation(
            raw(token),
            TokenSessionId,
            Some(std::ptr::addr_of_mut!(id).cast()),
            size_of_val(&id) as u32,
            &mut len,
        )
        .map_err(|_| UNAVAILABLE)?;
        if len as usize != size_of_val(&id) || id != session {
            return Err(UNAVAILABLE);
        }
        GetTokenInformation(
            raw(token),
            TokenUser,
            Some(storage.as_mut_ptr().cast()),
            size_of_val(&storage) as u32,
            &mut len,
        )
        .map_err(|_| UNAVAILABLE)?;
        let sid = (*storage.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        let mut result = windows::core::PWSTR::null();
        ConvertSidToStringSidW(sid, &mut result).map_err(|_| UNAVAILABLE)?;
        let text = result.to_string();
        let _ = LocalFree(HLOCAL(result.0.cast()));
        let text = text.map_err(|_| UNAVAILABLE)?;
        if matches!(text.as_str(), "S-1-5-18" | "S-1-5-19" | "S-1-5-20") {
            return Err(UNAVAILABLE);
        }
        Ok(text)
    }
}

fn pipe_name(nonce: &str) -> Checked<String> {
    let nonce = validate_worker_nonce(nonce).map_err(|_| UNAVAILABLE)?;
    Ok(format!(r"\\.\pipe\TailnetDeskPicker.{nonce}"))
}

fn verify_server(pipe: &File, session: u32) -> Checked<()> {
    let mut id = u32::MAX;
    // SAFETY: This client is connected and the session ID output is writable.
    unsafe { GetNamedPipeServerSessionId(raw(pipe), &mut id) }.map_err(|_| UNAVAILABLE)?;
    if id != session || !system_owner(pipe)? {
        return Err(UNAVAILABLE);
    }
    Ok(())
}

fn system_owner(pipe: &File) -> Checked<bool> {
    let mut owner = PSID::default();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: The connected pipe stays open. The owner SID borrows the returned
    // security descriptor and is inspected before LocalFree releases it.
    unsafe {
        GetSecurityInfo(
            raw(pipe),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            None,
            None,
            Some(&mut descriptor),
        )
        .ok()
        .map_err(|_| UNAVAILABLE)?;
        let trusted = !owner.0.is_null() && IsWellKnownSid(owner, WinLocalSystemSid).as_bool();
        let _ = LocalFree(HLOCAL(descriptor.0));
        Ok(trusted)
    }
}

/// The service binary's dedicated --pick-file entry point. An invocation from
/// the command line alone cannot display a dialog or obtain its result.
pub fn run_picker(nonce: &str) -> Result<(), &'static str> {
    let name = pipe_name(nonce)?;
    executable()?;
    let session = active_session()?;
    let pipe = connect_worker_pipe(&name, false, START_TIMEOUT).map_err(|_| UNAVAILABLE)?;
    verify_server(&pipe, session)?;
    let reply = match dialog::pick(session, None) {
        Ok(Some(path)) => Reply::Selected(
            path.into_os_string()
                .into_string()
                .map_err(|_| UNAVAILABLE)?,
        ),
        Ok(None) => Reply::Cancelled,
        Err(_) => Reply::Failed,
    };
    send_worker_message(&pipe, &AtomicBool::new(false), &reply, START_TIMEOUT)
        .map_err(|_| UNAVAILABLE)
}

/// Call on a dedicated blocking thread in a non-elevated desktop host.
pub fn pick_local() -> Result<Option<PathBuf>, String> {
    dialog::pick(active_session()?, None).map_err(str::to_owned)
}

/// The desktop host owns this future for exactly one connection. Dropping it
/// requests closure of that picker on its own STA, even inside the modal loop.
pub async fn pick_local_async() -> Result<Option<PathBuf>, String> {
    cancel::run(|request| dialog::pick(active_session()?, Some(request)))
        .await
        .map_err(str::to_owned)
}

/// The host worker supplies the file engine's verified console token. Dropping
/// this future also drops the picker job, including during pipe I/O.
pub async fn pick_as_user(token: Arc<OwnedHandle>) -> Result<Option<PathBuf>, String> {
    process::pick(token).await.map_err(str::to_owned)
}

#[cfg(test)]
mod tests;

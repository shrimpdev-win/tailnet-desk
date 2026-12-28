//! One-shot file and clipboard operations on an unlocked console. A privileged host
//! worker launches the helper, but only the interactive user's process runs the operation.
mod cancel;
mod clipboard;
mod dialog;
mod process;

use crate::{
    console_desktop, current_session, live_console, query_active_console_session_id,
    worker_ipc::{
        connect_worker_pipe, recv_worker_message, send_worker_message, validate_worker_nonce,
    },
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
use tailnet_desk_input::{ClipboardPayload, InputError};
use windows::Win32::{
    Foundation::{LocalFree, HANDLE, HLOCAL},
    Security::{
        Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT},
        IsWellKnownSid, WinLocalSystemSid, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    },
    System::Pipes::GetNamedPipeServerSessionId,
};

const UNAVAILABLE: &str = "File picker unavailable";
const START_TIMEOUT: Duration = Duration::from_secs(5);
/// Longer than the helper's own limits, so its answer normally arrives first.
const DROP_TIMEOUT: Duration = Duration::from_secs(6);
type Checked<T> = Result<T, &'static str>;

// Never derive Debug for the path-bearing reply, even for the local pipe.
#[derive(Deserialize, Serialize)]
enum Reply {
    Selected(String),
    Cancelled,
    Failed,
}

// Path-bearing as well, so no Debug here either.
#[derive(Deserialize, Serialize)]
struct DropRequest {
    path: String,
    x: i32,
    y: i32,
}

#[derive(Deserialize, Serialize)]
enum DropReply {
    Dropped,
    Refused,
    Failed,
}

impl Reply {
    fn selection(self) -> Checked<Option<PathBuf>> {
        match self {
            Self::Selected(path) => selected_path(path).map(Some),
            Self::Cancelled => Ok(None),
            Self::Failed => Err(UNAVAILABLE),
        }
    }
}

// No file access here. The transfer engine must still open and validate the
// selected source under the original user token before consuming it.
fn local_path(text: String) -> Checked<PathBuf> {
    absolute_path(text, |kind| {
        matches!(kind, Prefix::Disk(_) | Prefix::VerbatimDisk(_))
    })
}

/// A file on another PC cannot be sent either, but the transfer engine tells that reason.
/// It refuses such a path without opening it.
pub(crate) fn selected_path(text: String) -> Checked<PathBuf> {
    absolute_path(text, |kind| {
        matches!(
            kind,
            Prefix::Disk(_) | Prefix::VerbatimDisk(_) | Prefix::UNC(..) | Prefix::VerbatimUNC(..)
        )
    })
}

fn absolute_path(text: String, allowed: impl Fn(Prefix) -> bool) -> Checked<PathBuf> {
    if text.contains('\0') || text.encode_utf16().count() >= 32768 {
        return Err(UNAVAILABLE);
    }
    let path = PathBuf::from(text);
    let mut parts = path.components();
    if !matches!(parts.next(), Some(Component::Prefix(p)) if allowed(p.kind()))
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
    if !live_console(session) || !console(session) {
        crate::helper::console_user::Check::new("picker", session).warn("inactive_session", None);
        return Err(UNAVAILABLE);
    }
    Ok(session)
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
    let mut check = crate::helper::console_user::Check::new("picker", session);
    let user = check.inspect(raw(token)).map_err(|_| UNAVAILABLE)?;
    check.verify(raw(token), false).map_err(|_| UNAVAILABLE)?;
    Ok(user.sid)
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

fn verified_pipe(nonce: &str) -> Checked<(File, u32)> {
    let name = pipe_name(nonce)?;
    executable()?;
    let session = active_session()?;
    let pipe = connect_worker_pipe(&name, false, START_TIMEOUT).map_err(|_| UNAVAILABLE)?;
    verify_server(&pipe, session)?;
    Ok((pipe, session))
}

/// The service binary's dedicated --pick-file entry point. An invocation from
/// the command line alone cannot display a dialog or obtain its result.
pub fn run_picker(nonce: &str) -> Result<(), &'static str> {
    let (pipe, session) = verified_pipe(nonce)?;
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

/// The --drop-file entry point. The path and position only ever arrive over the pipe that
/// the host worker owns, never on the command line.
pub fn run_drop(nonce: &str) -> Result<(), &'static str> {
    let (pipe, _) = verified_pipe(nonce)?;
    let stop = AtomicBool::new(false);
    let request: DropRequest =
        recv_worker_message(&pipe, &stop, Some(START_TIMEOUT)).map_err(|_| UNAVAILABLE)?;
    let path = local_path(request.path)?;
    let reply = match crate::file_drag::drop_at(&path, request.x, request.y) {
        Ok(true) => DropReply::Dropped,
        Ok(false) => DropReply::Refused,
        Err(_) => DropReply::Failed,
    };
    send_worker_message(&pipe, &stop, &reply, START_TIMEOUT).map_err(|_| UNAVAILABLE)
}

/// The --read-shared-clipboard entry point. Only the authenticated host can supply
/// the sequence and the image policy, and only over this one connection.
pub fn run_read_shared_clipboard(nonce: &str) -> Result<(), &'static str> {
    let (pipe, session) = verified_pipe(nonce)?;
    clipboard::serve(&pipe, session)
}

/// Blocking. Read one authorized copy as the verified console user.
pub(crate) fn read_shared_clipboard(
    token: &OwnedHandle,
    sequence: u32,
    allow_images: bool,
    allowed: &dyn Fn() -> bool,
) -> Result<(Option<ClipboardPayload>, u32), InputError> {
    process::read_clipboard(
        token,
        clipboard::Request {
            sequence,
            allow_images,
        },
        allowed,
    )
}

/// Blocking. Drops a file for the verified console user at a physical position. `Ok(false)`
/// means that the window there does not take files.
pub(crate) fn drop_as_user(
    token: &OwnedHandle,
    path: String,
    x: i32,
    y: i32,
) -> Result<bool, &'static str> {
    process::drop_file(token, &DropRequest { path, x, y })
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

use super::{
    active_session, clipboard, console, executable, pipe_name, raw, user_sid, Checked, DropReply,
    DropRequest, Reply, DROP_TIMEOUT, START_TIMEOUT, UNAVAILABLE,
};
use crate::{
    build_pipe_sddl, caller, is_running_as_system,
    worker_ipc::{
        accept_worker_pipe_unless, create_worker_pipe, recv_worker_message, send_worker_message,
    },
    PipeSecurityConfig,
};
use std::{
    fs::File,
    os::windows::io::{FromRawHandle, OwnedHandle},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tailnet_desk_input::{clipboard_sequence, ClipboardPayload, InputError};
use tokio::task::spawn_blocking;
use windows::{
    core::{HSTRING, PWSTR},
    Win32::System::{
        Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock},
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
            SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        },
        Threading::{
            CreateProcessAsUserW, ResumeThread, TerminateProcess, CREATE_NO_WINDOW,
            CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, PROCESS_INFORMATION, STARTUPINFOW,
        },
    },
};

// The future is the only owner of the job while the child runs. In particular,
// the blocking pipe task never holds a job handle that could delay cancellation.
struct Lifetime {
    job: OwnedHandle,
    stop: Arc<AtomicBool>,
}

impl Lifetime {
    fn new() -> Checked<Self> {
        // SAFETY: An unnamed, non-inheritable job with the exact limit struct.
        unsafe {
            let job = OwnedHandle::from_raw_handle(
                CreateJobObjectW(None, None).map_err(|_| UNAVAILABLE)?.0,
            );
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(
                raw(&job),
                JobObjectExtendedLimitInformation,
                std::ptr::addr_of!(limits).cast(),
                size_of_val(&limits) as u32,
            )
            .map_err(|_| UNAVAILABLE)?;
            Ok(Self {
                job,
                stop: Arc::default(),
            })
        }
    }

    // Pipe completion can win a cancellation race. Once revoked, this operation
    // must stay cancelled even if the same user unlocks the desktop again.
    fn permits(&self, allowed: impl FnOnce() -> bool) -> bool {
        if self.stop.load(Ordering::Acquire) {
            return false;
        }
        let permitted = allowed();
        if !permitted {
            self.stop.store(true, Ordering::Release);
        }
        permitted
    }

    fn assign(&self, process: &impl std::os::windows::io::AsRawHandle) -> Checked<()> {
        // SAFETY: The job and suspended process are both owned by the caller.
        unsafe { AssignProcessToJobObject(raw(&self.job), raw(process)) }.map_err(|_| UNAVAILABLE)
    }
}

impl Drop for Lifetime {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Closing the last job handle also terminates a still-open dialog.
    }
}

struct Pending {
    process: OwnedHandle,
    thread: OwnedHandle,
    pid: u32,
    session: u32,
    sid: String,
    pipe: File,
}

fn permission(session: u32, sid: &str) -> bool {
    console(session) && caller::active_user_sid().as_deref() == Some(sid)
}

fn prepare(token: &OwnedHandle, mode: &str) -> Checked<(Lifetime, Pending)> {
    if !is_running_as_system() {
        return Err(UNAVAILABLE);
    }
    let session = active_session()?;
    let sid = user_sid(token, session)?;
    let failed = |stage, error: Option<&windows::core::Error>| {
        let mut check = crate::helper::console_user::Check::new("picker_launch", session);
        let _ = check.inspect(raw(token));
        check.warn(stage, error);
        UNAVAILABLE
    };
    let exe = executable()?;
    let path = exe.to_str().ok_or(UNAVAILABLE)?;
    let dir = HSTRING::from(exe.parent().ok_or(UNAVAILABLE)?.as_os_str());
    let nonce = format!("{:032x}", rand::random::<u128>());
    let acl = build_pipe_sddl(&PipeSecurityConfig {
        allow_system: true,
        allow_administrators: false,
        allowed_user_sid: Some(sid.clone()),
    })
    .map_err(|_| UNAVAILABLE)?;
    let pipe =
        create_worker_pipe(&pipe_name(&nonce)?, &format!("O:SY{acl}")).map_err(|_| UNAVAILABLE)?;
    let lifetime = Lifetime::new()?;
    let mut command: Vec<u16> = format!("\"{path}\" {mode} {nonce}")
        .encode_utf16()
        .chain([0])
        .collect();
    let mut desktop: Vec<u16> = r"winsta0\default".encode_utf16().chain([0]).collect();
    let start = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        lpDesktop: PWSTR(desktop.as_mut_ptr()),
        ..Default::default()
    };
    let mut info = PROCESS_INFORMATION::default();
    let mut env = std::ptr::null_mut();
    if !permission(session, &sid) {
        return Err(failed("console_changed", None));
    }
    // SAFETY: All input buffers remain live until creation completes. No handles
    // are inherited. The user process stays suspended until assigned to the job.
    unsafe {
        CreateEnvironmentBlock(&mut env, raw(token), false)
            .map_err(|e| failed("environment", Some(&e)))?;
        let result = CreateProcessAsUserW(
            raw(token),
            &HSTRING::from(path),
            PWSTR(command.as_mut_ptr()),
            None,
            None,
            false,
            CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED,
            Some(env),
            &dir,
            &start,
            &mut info,
        );
        let _ = DestroyEnvironmentBlock(env);
        result.map_err(|e| failed("launch_as_user", Some(&e)))?;
        let process = OwnedHandle::from_raw_handle(info.hProcess.0);
        let thread = OwnedHandle::from_raw_handle(info.hThread.0);
        if lifetime.assign(&process).is_err() {
            let _ = TerminateProcess(raw(&process), 1);
            return Err(UNAVAILABLE);
        }
        Ok((
            lifetime,
            Pending {
                process,
                thread,
                pid: info.dwProcessId,
                session,
                sid,
                pipe,
            },
        ))
    }
}

impl Pending {
    /// Let the child run and wait until it is the one connected to our pipe.
    fn start(&self, stopped: impl Fn() -> bool) -> Checked<()> {
        if stopped() || !permission(self.session, &self.sid) {
            return Err(UNAVAILABLE);
        }
        // SAFETY: This is the primary thread of our suspended, job-bound child.
        if unsafe { ResumeThread(raw(&self.thread)) } == u32::MAX {
            return Err(UNAVAILABLE);
        }
        accept_worker_pipe_unless(
            &self.pipe,
            Some(raw(&self.process)),
            Some(self.pid),
            &stopped,
            START_TIMEOUT,
        )
        .map_err(|_| UNAVAILABLE)
    }

    fn receive(self, stop: &AtomicBool) -> Checked<Option<PathBuf>> {
        self.start(|| stop.load(Ordering::Acquire))?;
        let reply: Reply = recv_worker_message(&self.pipe, stop, None).map_err(|_| UNAVAILABLE)?;
        if stop.load(Ordering::Acquire) || !permission(self.session, &self.sid) {
            return Err(UNAVAILABLE);
        }
        reply.selection()
    }
}

/// Blocking and bounded. Ending the child early is safe: it never holds a mouse button.
pub(super) fn drop_file(token: &OwnedHandle, request: &DropRequest) -> Checked<bool> {
    let (lifetime, pending) = prepare(token, "--drop-file")?;
    pending.start(|| lifetime.stop.load(Ordering::Acquire))?;
    send_worker_message(&pending.pipe, &lifetime.stop, request, START_TIMEOUT)
        .map_err(|_| UNAVAILABLE)?;
    match recv_worker_message(&pending.pipe, &lifetime.stop, Some(DROP_TIMEOUT)) {
        Ok(DropReply::Dropped) => Ok(true),
        Ok(DropReply::Refused) => Ok(false),
        Ok(DropReply::Failed) | Err(_) => Err(UNAVAILABLE),
    }
}

pub(super) fn read_clipboard(
    token: &OwnedHandle,
    request: clipboard::Request,
    allowed: &dyn Fn() -> bool,
) -> Result<(Option<ClipboardPayload>, u32), InputError> {
    let unavailable = || InputError::Clipboard("shared clipboard unavailable".into());
    if request.sequence == 0 || !allowed() {
        return Err(unavailable());
    }
    let (lifetime, pending) =
        prepare(token, "--read-shared-clipboard").map_err(|_| unavailable())?;
    pending
        .start(|| !lifetime.permits(allowed))
        .map_err(|_| unavailable())?;
    let permitted = || lifetime.permits(|| allowed() && permission(pending.session, &pending.sid));
    if !permitted() || clipboard_sequence() != request.sequence {
        return Err(unavailable());
    }
    send_worker_message(&pending.pipe, &lifetime.stop, &request, START_TIMEOUT)
        .map_err(|_| unavailable())?;
    // Receive rechecks permission through the final decode. Delayed rendering
    // can change the sequence; the host checks the returned number instead.
    clipboard::receive(&pending.pipe, request, &permitted)
}

pub(super) async fn pick(token: Arc<OwnedHandle>) -> Checked<Option<PathBuf>> {
    // If preparation outlives cancellation the job is dropped without resuming
    // the suspended child. All WTS and pipe waits stay off the session reader.
    let (lifetime, pending) = spawn_blocking(move || prepare(&token, "--pick-file"))
        .await
        .map_err(|_| UNAVAILABLE)??;
    let session = pending.session;
    let stop = lifetime.stop.clone();
    let mut reader = spawn_blocking(move || pending.receive(&stop));
    loop {
        tokio::select! {
            result = &mut reader => return result.map_err(|_| UNAVAILABLE)?,
            _ = tokio::time::sleep(Duration::from_millis(75)) => {
                if !console(session) {
                    return Err(UNAVAILABLE);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::windows::process::CommandExt, process::Command};
    use windows::Win32::{Foundation::WAIT_OBJECT_0, System::Threading::WaitForSingleObject};

    #[test]
    fn unlocking_cannot_reauthorize_an_in_flight_clipboard_read() {
        let lifetime = Lifetime::new().unwrap();
        assert!(lifetime.permits(|| true));
        assert!(!lifetime.permits(|| false));
        assert!(!lifetime.permits(|| true));
    }

    #[tokio::test]
    async fn cancelling_the_future_terminates_the_child_without_displaying_ui() {
        let lifetime = Lifetime::new().unwrap();
        let stop = lifetime.stop.clone();
        // An inert, suspended copy of the test binary never runs any user code.
        let mut child = Command::new(std::env::current_exe().unwrap())
            .creation_flags((CREATE_NO_WINDOW | CREATE_SUSPENDED).0)
            .spawn()
            .unwrap();
        if lifetime.assign(&child).is_err() {
            let _ = child.kill();
            let _ = child.wait();
            panic!("could not bind suspended fixture to job");
        }
        let task = tokio::spawn(async move {
            let _lifetime = lifetime;
            std::future::pending::<()>().await;
        });
        tokio::task::yield_now().await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(stop.load(Ordering::Acquire));
        // SAFETY: The process handle remains open while waiting for job teardown.
        let state = unsafe { WaitForSingleObject(raw(&child), 3000) };
        if state != WAIT_OBJECT_0 {
            let _ = child.kill();
        }
        let _ = child.wait();
        assert_eq!(state, WAIT_OBJECT_0);
    }
}

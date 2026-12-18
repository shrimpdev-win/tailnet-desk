//! Private SYSTEM-only named pipe IPC between Session 0 `HostManager` and `--host-worker`.
use super::ServiceError;
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    fs::{File, OpenOptions},
    os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    sync::atomic::{AtomicBool, Ordering},
    thread::sleep,
    time::{Duration, Instant},
};
use tailnet_desk_protocol::{
    decode_ipc_message, encode_ipc_message, ServiceApprovalItem, ServiceHostOptions,
    ServiceHostSession, MAX_IPC_MESSAGE_BYTES,
};
use windows::{
    core::HSTRING,
    Win32::{
        Foundation::{
            LocalFree, ERROR_ACCESS_DENIED, ERROR_IO_PENDING, ERROR_PIPE_BUSY,
            ERROR_PIPE_CONNECTED, HANDLE, HLOCAL, WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
            },
            PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
        },
        Storage::FileSystem::{
            ReadFile, WriteFile, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED,
            PIPE_ACCESS_DUPLEX, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
        },
        System::{
            Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId,
                GetNamedPipeServerSessionId, SetNamedPipeHandleState, PIPE_READMODE_MESSAGE,
                PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_MESSAGE, PIPE_WAIT,
            },
            Threading::{CreateEventW, WaitForSingleObject},
            IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
        },
    },
};
use zeroize::Zeroizing;

#[derive(Serialize, Deserialize)]
pub(crate) struct Envelope<T> {
    pub seq: u64,
    pub body: T,
}

pub(crate) fn exchange_worker(
    pipe: &File,
    stop: &AtomicBool,
    seq: &mut u64,
    cmd: &WorkerCommand,
    timeout: Duration,
) -> Result<WorkerReply, ServiceError> {
    *seq = seq
        .checked_add(1)
        .ok_or_else(|| pipe_error("worker sequence exhausted"))?;
    let request = Envelope {
        seq: *seq,
        body: cmd,
    };
    let deadline = Instant::now() + timeout;
    send_worker_message(pipe, stop, &request, timeout)?;
    loop {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(|| pipe_error("worker reply timed out"))?;
        let reply: Envelope<WorkerReply> = recv_worker_message(pipe, stop, Some(remaining))?;
        if reply.seq == request.seq {
            return Ok(reply.body);
        }
        if reply.seq == 0 || reply.seq > request.seq {
            return Err(pipe_error("invalid worker reply sequence"));
        }
        // A late reply may precede the current one. Never extend the deadline.
    }
}

/// Strictly LocalSystem only: zero user or administrator access.
pub const WORKER_PIPE_SDDL: &str = "D:P(A;;GA;;;SY)";
const WORKER_BUFFER: u32 = (MAX_IPC_MESSAGE_BYTES + 4) as u32;
const POLL: Duration = Duration::from_millis(15);

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub(crate) enum WorkerCommand {
    GetSnapshot,
    RespondApproval {
        request_id: String,
        allow: bool,
        #[serde(default)]
        remember: bool,
    },
    Disconnect,
    SetPrivacyPaused {
        paused: bool,
    },
    ReloadPin,
    UpdateOptions {
        options: ServiceHostOptions,
    },
    Shutdown,
}

impl fmt::Debug for WorkerCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::GetSnapshot => f.write_str("GetSnapshot"),
            Self::RespondApproval { allow, .. } => f
                .debug_struct("RespondApproval")
                .field("allow", allow)
                .finish_non_exhaustive(),
            Self::Disconnect => f.write_str("Disconnect"),
            Self::SetPrivacyPaused { .. } => f.write_str("SetPrivacyPaused(..)"),
            Self::ReloadPin => f.write_str("ReloadPin"),
            Self::UpdateOptions { .. } => f.write_str("UpdateOptions(..)"),
            Self::Shutdown => f.write_str("Shutdown"),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "res", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub(crate) enum WorkerReply {
    Snapshot {
        bind_ip: Option<String>,
        port: u16,
        unattended_pin_configured: bool,
        host_fingerprint_sha256: Option<String>,
        allow_uac_control: bool,
        active_session: Option<ServiceHostSession>,
        pending_approvals: Vec<ServiceApprovalItem>,
    },
    Ack {
        ok: bool,
        detail: String,
    },
    Error {
        message: String,
    },
}

impl fmt::Debug for WorkerReply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Snapshot {
                active_session,
                pending_approvals,
                ..
            } => f
                .debug_struct("Snapshot")
                .field("active_session", active_session)
                .field("pending_count", &pending_approvals.len())
                .finish_non_exhaustive(),
            Self::Ack { ok, .. } => f.debug_tuple("Ack").field(ok).finish(),
            Self::Error { .. } => f.write_str("Error(..)"),
        }
    }
}

pub fn validate_worker_nonce(nonce: &str) -> Result<String, ServiceError> {
    if nonce.len() != 32 || !nonce.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ServiceError::AccessDenied("invalid worker nonce".into()));
    }
    Ok(nonce.to_ascii_lowercase())
}

pub fn worker_pipe_name(nonce: &str) -> Result<String, ServiceError> {
    let clean = validate_worker_nonce(nonce)?;
    Ok(format!(r"\\.\pipe\TailnetDeskWorker.{clean}"))
}

fn pipe_error(e: impl fmt::Display) -> ServiceError {
    ServiceError::PipeIo(e.to_string())
}

fn raw_file(file: &File) -> HANDLE {
    HANDLE(file.as_raw_handle())
}

pub(crate) fn create_worker_pipe(name: &str, sddl: &str) -> Result<File, ServiceError> {
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: SDDL conversion allocates a self-relative security descriptor that
    // CreateNamedPipeW copies synchronously before LocalFree releases it.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            &HSTRING::from(sddl),
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )?;
        let attrs = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: false.into(),
        };
        let pipe = CreateNamedPipeW(
            &HSTRING::from(name),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            WORKER_BUFFER,
            WORKER_BUFFER,
            0,
            Some(&attrs),
        );
        let error = pipe.is_invalid().then(std::io::Error::last_os_error);
        let _ = LocalFree(HLOCAL(descriptor.0));
        if let Some(e) = error {
            if e.raw_os_error() == Some(ERROR_ACCESS_DENIED.0 as i32) {
                return Err(ServiceError::PipeSquatted);
            }
            return Err(pipe_error(e));
        }
        Ok(File::from_raw_handle(pipe.0))
    }
}

fn overlapped_io(
    pipe: &File,
    stop: &AtomicBool,
    deadline: Option<Instant>,
    child: Option<HANDLE>,
    start: impl FnOnce(HANDLE, *mut OVERLAPPED) -> windows::core::Result<()>,
) -> Result<u32, ServiceError> {
    let handle = raw_file(pipe);
    // SAFETY: Private unnamed manual-reset event owned until kernel completion.
    let owned = unsafe { OwnedHandle::from_raw_handle(CreateEventW(None, true, false, None)?.0) };
    let event = HANDLE(owned.as_raw_handle());
    let mut ov = OVERLAPPED {
        hEvent: event,
        ..Default::default()
    };
    let mut count = 0u32;
    if let Err(err) = start(handle, &mut ov) {
        if err.code() == ERROR_PIPE_CONNECTED.to_hresult() {
            return Ok(0);
        }
        if err.code() != ERROR_IO_PENDING.to_hresult() {
            return Err(pipe_error(err));
        }
        loop {
            // SAFETY: event stays owned until CancelIoEx + GetOverlappedResult drain completes.
            let state = unsafe { WaitForSingleObject(event, 25) };
            if state == WAIT_OBJECT_0 {
                break;
            }
            let child_exited = child
                .is_some_and(|proc_h| unsafe { WaitForSingleObject(proc_h, 0) } != WAIT_TIMEOUT);
            let expired = deadline.is_some_and(|end| Instant::now() >= end);
            if state != WAIT_TIMEOUT || stop.load(Ordering::Acquire) || expired || child_exited {
                // SAFETY: Cancel only this operation and wait before releasing ov/buffers.
                unsafe {
                    let _ = CancelIoEx(handle, Some(&ov));
                }
                // Completion can win the cancellation race. Drain and use its actual byte count.
                break;
            }
        }
    }
    // SAFETY: Operation finished or event signalled.
    unsafe { GetOverlappedResult(handle, &ov, &mut count, true) }.map_err(pipe_error)?;
    Ok(count)
}

pub(crate) fn accept_worker_pipe(
    pipe: &File,
    child: Option<HANDLE>,
    expected_pid: Option<u32>,
    stop: &AtomicBool,
    timeout: Duration,
) -> Result<(), ServiceError> {
    overlapped_io(
        pipe,
        stop,
        Some(Instant::now() + timeout),
        child,
        |h, ov| {
            // SAFETY: overlapped_io pins ov through completion/cancellation.
            unsafe { ConnectNamedPipe(h, Some(ov)) }
        },
    )?;
    if let Some(expected) = expected_pid {
        let mut actual = 0u32;
        // SAFETY: pipe is connected.
        unsafe {
            GetNamedPipeClientProcessId(raw_file(pipe), &mut actual)?;
        }
        if actual != expected {
            return Err(ServiceError::AccessDenied(
                "unexpected worker pipe client PID".into(),
            ));
        }
    }
    Ok(())
}

pub(crate) fn connect_worker_pipe(
    name: &str,
    require_session_zero: bool,
    timeout: Duration,
) -> Result<File, ServiceError> {
    let mut options = OpenOptions::new();
    options
        .access_mode(super::CLIENT_ACCESS)
        .custom_flags(FILE_FLAG_OVERLAPPED.0)
        .security_qos_flags((SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION).0);
    let deadline = Instant::now() + timeout;
    let pipe = loop {
        match options.open(name) {
            Ok(file) => break file,
            Err(e)
                if e.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32)
                    && Instant::now() < deadline =>
            {
                sleep(POLL);
            }
            Err(e) => return Err(pipe_error(e)),
        }
    };
    if require_session_zero {
        let mut server_session = u32::MAX;
        // SAFETY: Connected pipe handle is live.
        unsafe {
            GetNamedPipeServerSessionId(raw_file(&pipe), &mut server_session)?;
        }
        if server_session != 0 {
            return Err(ServiceError::AccessDenied(
                "worker pipe server is not in Session 0".into(),
            ));
        }
    }
    // SAFETY: The opened handle has FILE_WRITE_ATTRIBUTES via CLIENT_ACCESS.
    unsafe {
        SetNamedPipeHandleState(raw_file(&pipe), Some(&PIPE_READMODE_MESSAGE), None, None)?;
    }
    Ok(pipe)
}

pub(crate) fn send_worker_message<T: Serialize>(
    pipe: &File,
    stop: &AtomicBool,
    value: &T,
    timeout: Duration,
) -> Result<(), ServiceError> {
    let bytes = Zeroizing::new(encode_ipc_message(value)?);
    let written = overlapped_io(pipe, stop, Some(Instant::now() + timeout), None, |h, ov| {
        // SAFETY: bytes stays pinned until overlapped_io returns.
        unsafe { WriteFile(h, Some(&bytes), None, Some(ov)) }
    })?;
    if written as usize != bytes.len() {
        return Err(pipe_error("incomplete worker pipe write"));
    }
    Ok(())
}

pub(crate) fn recv_worker_message<T: serde::de::DeserializeOwned>(
    pipe: &File,
    stop: &AtomicBool,
    timeout: Option<Duration>,
) -> Result<T, ServiceError> {
    let mut buf = Zeroizing::new(vec![0u8; WORKER_BUFFER as usize]);
    let deadline = timeout.map(|d| Instant::now() + d);
    let n = overlapped_io(pipe, stop, deadline, None, |h, ov| {
        // SAFETY: buf stays pinned until overlapped_io returns.
        unsafe { ReadFile(h, Some(&mut buf), None, Some(ov)) }
    })? as usize;
    let (value, used) =
        decode_ipc_message(&buf[..n]).map_err(|_| pipe_error("invalid worker pipe message"))?;
    if used != n {
        return Err(pipe_error("trailing worker pipe data"));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_pipe_sddl_allows_only_system_and_validates_nonce() {
        assert_eq!(WORKER_PIPE_SDDL, "D:P(A;;GA;;;SY)");
        for forbidden in ["BA", "WD", "AU", "IU", "OW"] {
            assert!(!WORKER_PIPE_SDDL.contains(forbidden));
        }
        let valid = "0123456789abcdefABCDEF0123456789";
        assert_eq!(
            worker_pipe_name(valid).unwrap(),
            r"\\.\pipe\TailnetDeskWorker.0123456789abcdefabcdef0123456789"
        );
        for bad in ["", "short", "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz", r"..\foo"] {
            assert!(worker_pipe_name(bad).is_err());
        }
    }

    #[test]
    fn delayed_ack_cannot_confirm_a_new_security_command() {
        let name = worker_pipe_name(&format!("{:032x}", rand::random::<u128>())).unwrap();
        let server = create_worker_pipe(&name, "D:P(A;;GA;;;OW)").unwrap();
        let stop = AtomicBool::new(false);
        let wait = Duration::from_secs(3);
        std::thread::scope(|scope| {
            let t = scope.spawn(|| {
                accept_worker_pipe(&server, None, Some(std::process::id()), &stop, wait).unwrap();
                let old: Envelope<WorkerCommand> =
                    recv_worker_message(&server, &stop, Some(wait)).unwrap();
                // Delay the first ACK until we know the first exchange has timed out.
                let next: Envelope<WorkerCommand> =
                    recv_worker_message(&server, &stop, Some(wait)).unwrap();
                assert_eq!((old.seq, next.seq), (1, 2));
                assert_eq!(next.body, WorkerCommand::ReloadPin);
                for (seq, ok) in [(old.seq, true), (next.seq, false)] {
                    let body = WorkerReply::Ack {
                        ok,
                        detail: String::new(),
                    };
                    send_worker_message(&server, &stop, &Envelope { seq, body }, wait).unwrap();
                }
                let _: Envelope<WorkerCommand> =
                    recv_worker_message(&server, &stop, Some(wait)).unwrap();
            });
            let client = connect_worker_pipe(&name, false, wait).unwrap();
            let mut seq = 0;
            assert!(exchange_worker(
                &client,
                &stop,
                &mut seq,
                &WorkerCommand::Disconnect,
                Duration::from_millis(100)
            )
            .is_err());
            assert!(matches!(
                exchange_worker(&client, &stop, &mut seq, &WorkerCommand::ReloadPin, wait),
                Ok(WorkerReply::Ack { ok: false, .. })
            ));
            send_worker_message(
                &client,
                &stop,
                &Envelope {
                    seq: 3,
                    body: WorkerCommand::Shutdown,
                },
                wait,
            )
            .unwrap();
            t.join().unwrap();
        });
    }

    #[test]
    fn worker_pipe_round_trip_and_redacted_debug() {
        let nonce = format!("{:032x}", rand::random::<u128>());
        let name = worker_pipe_name(&nonce).unwrap();
        let server = create_worker_pipe(&name, "D:P(A;;GA;;;OW)").unwrap();
        let stop = AtomicBool::new(false);
        let reply = std::thread::scope(|scope| {
            let t = scope.spawn(|| {
                accept_worker_pipe(
                    &server,
                    None,
                    Some(std::process::id()),
                    &stop,
                    Duration::from_secs(3),
                )
                .unwrap();
                let cmd: WorkerCommand =
                    recv_worker_message(&server, &stop, Some(Duration::from_secs(3))).unwrap();
                assert_eq!(cmd, WorkerCommand::GetSnapshot);
                let out = WorkerReply::Snapshot {
                    bind_ip: Some("100.64.0.9".into()),
                    port: 41730,
                    unattended_pin_configured: true,
                    host_fingerprint_sha256: Some("a".repeat(64)),
                    allow_uac_control: true,
                    active_session: Some(ServiceHostSession {
                        session_id: "secret-session-id".into(),
                        peer_id: "peer-1".into(),
                        peer_name: "Peer".into(),
                        peer_ip: "100.64.0.2".into(),
                        state: "connected".into(),
                        view_only: false,
                        active_desktop: tailnet_desk_protocol::DesktopKind::Winlogon,
                        uac_control_active: true,
                        privacy_paused: false,
                        host_curtain_active: false,
                    }),
                    pending_approvals: vec![],
                };
                assert!(!format!("{out:?}").contains("secret-session-id"));
                send_worker_message(&server, &stop, &out, Duration::from_secs(3)).unwrap();
            });
            let client = connect_worker_pipe(&name, false, Duration::from_secs(3)).unwrap();
            send_worker_message(
                &client,
                &stop,
                &WorkerCommand::GetSnapshot,
                Duration::from_secs(3),
            )
            .unwrap();
            let got: WorkerReply =
                recv_worker_message(&client, &stop, Some(Duration::from_secs(3))).unwrap();
            t.join().unwrap();
            got
        });
        assert!(matches!(
            reply,
            WorkerReply::Snapshot {
                allow_uac_control: true,
                unattended_pin_configured: true,
                ..
            }
        ));
    }
}

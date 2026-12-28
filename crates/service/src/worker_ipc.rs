//! Private SYSTEM-only named pipe IPC between Session 0 `HostManager` and `--host-worker`.
use super::{pipe_io, HostStop, ServiceError};
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    fs::{File, OpenOptions},
    os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle},
    },
    sync::atomic::{AtomicBool, Ordering},
    thread::sleep,
    time::{Duration, Instant},
};
use tailnet_desk_protocol::{
    EffectiveInboundPolicy, HostNotReceiving, ServiceApprovalItem, ServiceHostOptions,
    ServiceHostSession,
};
use windows::{
    core::HSTRING,
    Win32::{
        Foundation::{
            LocalFree, ERROR_ACCESS_DENIED, ERROR_PIPE_BUSY, HANDLE, HLOCAL, WAIT_TIMEOUT,
        },
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
            },
            PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
        },
        Storage::FileSystem::{
            FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX,
            SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
        },
        System::{
            Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId,
                GetNamedPipeServerSessionId, SetNamedPipeHandleState, PIPE_READMODE_MESSAGE,
                PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_MESSAGE, PIPE_WAIT,
            },
            Threading::WaitForSingleObject,
        },
    },
};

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
const WORKER_BUFFER: u32 = 64 * 1024 + 4;
const POLL: Duration = Duration::from_millis(15);

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub(crate) enum WorkerCommand {
    GetSnapshot,
    /// Close admission before reporting whether an established session remains.
    PrepareDisarm,
    RespondApproval {
        request_id: String,
        allow: bool,
        #[serde(default)]
        remember: bool,
        /// Not carried out after this moment of `worker_ticks`. The user has been told by
        /// then that the outcome is not known.
        #[serde(default)]
        expires: Option<u32>,
    },
    /// Ends this session and no later one.
    Disconnect {
        session_id: String,
    },
    SetPrivacyPaused {
        paused: bool,
        /// Only this session. `None` means whoever is connected.
        #[serde(default)]
        session_id: Option<String>,
        /// Resumes only this pause, see `ActiveSlot::pause`. `None` means any.
        #[serde(default)]
        pause: Option<u64>,
        /// Not resumed after this moment, as for an approval.
        #[serde(default)]
        expires: Option<u32>,
    },
    ReloadPin,
    /// Private SYSTEM pipe only. End the transport using this revoked grant.
    RevokeDeviceLease {
        id: String,
    },
    /// Remembering is off: end every transport that uses such a grant.
    RevokeAllDeviceLeases,
    EnforcePeerPolicy {
        network: String,
        peer_id: String,
        policy: EffectiveInboundPolicy,
    },
    EnforcePeerViewOnly {
        network: String,
        peer_id: String,
    },
    /// Re-evaluate every live peer against the saved policy.
    EnforceDefaultPolicy,
    /// Recheck admission from the committed policy, never from pipe-supplied tags.
    EnforcePeerTagPolicy,
    UpdateOptions {
        options: ServiceHostOptions,
        /// Only a deliberate SetAllowHevc(true) may clear the crash history.
        #[serde(default)]
        retry_hevc: bool,
    },
    WakeListener,
    Shutdown {
        #[serde(default)]
        cause: HostStop,
    },
}

impl WorkerCommand {
    pub(crate) fn update_options(options: ServiceHostOptions) -> Self {
        Self::UpdateOptions {
            options,
            retry_hevc: false,
        }
    }
}

impl fmt::Debug for WorkerCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::GetSnapshot => f.write_str("GetSnapshot"),
            Self::PrepareDisarm => f.write_str("PrepareDisarm"),
            Self::RespondApproval { allow, .. } => f
                .debug_struct("RespondApproval")
                .field("allow", allow)
                .finish_non_exhaustive(),
            Self::Disconnect { .. } => f.write_str("Disconnect(..)"),
            Self::SetPrivacyPaused { .. } => f.write_str("SetPrivacyPaused(..)"),
            Self::ReloadPin => f.write_str("ReloadPin"),
            Self::RevokeDeviceLease { .. } => f.write_str("RevokeDeviceLease(..)"),
            Self::RevokeAllDeviceLeases => f.write_str("RevokeAllDeviceLeases"),
            Self::EnforcePeerPolicy { policy, .. } => f
                .debug_struct("EnforcePeerPolicy")
                .field("policy", policy)
                .finish_non_exhaustive(),
            Self::EnforcePeerViewOnly { .. } => f.write_str("EnforcePeerViewOnly(..)"),
            Self::EnforceDefaultPolicy => f.write_str("EnforceDefaultPolicy"),
            Self::EnforcePeerTagPolicy => f.write_str("EnforcePeerTagPolicy"),
            Self::UpdateOptions { .. } => f.write_str("UpdateOptions(..)"),
            Self::WakeListener => f.write_str("WakeListener"),
            Self::Shutdown { cause } => f.debug_tuple("Shutdown").field(cause).finish(),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorkerReceive {
    pub(crate) user_sid: String,
    pub(crate) windows_session: u32,
    pub(crate) id: String,
    pub(crate) saved_name: String,
    pub(crate) size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) expires_at_tick: Option<u32>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorkerSnapshot {
    pub(crate) bind_ip: Option<String>,
    pub(crate) port: u16,
    pub(crate) unattended_pin_configured: bool,
    pub(crate) host_fingerprint_sha256: Option<String>,
    pub(crate) allow_uac_control: bool,
    #[serde(default)]
    pub(crate) allow_hevc: bool,
    pub(crate) active_session: Option<ServiceHostSession>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) active_network: Option<String>,
    /// Only the worker can attest which tailnet the viewer was verified on.
    /// Older workers supply no proof, even if the display name matches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) active_dns_suffix: Option<String>,
    pub(crate) pending_approvals: Vec<ServiceApprovalItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) recent_receives: Vec<WorkerReceive>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) not_receiving: Option<HostNotReceiving>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "res", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub(crate) enum WorkerReply {
    Snapshot(Box<WorkerSnapshot>),
    Ack { ok: bool, detail: String },
    Error { message: String },
}

impl fmt::Debug for WorkerReply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Snapshot(snapshot) => f
                .debug_struct("Snapshot")
                .field("active_session", &snapshot.active_session)
                .field("pending_count", &snapshot.pending_approvals.len())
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

#[cfg(test)]
pub(crate) fn accept_worker_pipe(
    pipe: &File,
    child: Option<HANDLE>,
    expected_pid: Option<u32>,
    stop: &AtomicBool,
    timeout: Duration,
) -> Result<(), ServiceError> {
    let stopped = || stop.load(Ordering::Acquire);
    accept_worker_pipe_unless(pipe, child, expected_pid, &stopped, timeout)
}

/// Wait for the expected worker, giving up when the caller cancels.
pub(crate) fn accept_worker_pipe_unless(
    pipe: &File,
    child: Option<HANDLE>,
    expected_pid: Option<u32>,
    stopped: &dyn Fn() -> bool,
    timeout: Duration,
) -> Result<(), ServiceError> {
    let deadline = Instant::now() + timeout;
    pipe_io::overlapped_io(
        pipe,
        || {
            let child_exited = child.is_some_and(|proc_h| {
                // SAFETY: Caller supplies a live child process handle for polling exit.
                unsafe { WaitForSingleObject(proc_h, 0) != WAIT_TIMEOUT }
            });
            stopped() || Instant::now() >= deadline || child_exited
        },
        None,
        |h, ov| {
            // SAFETY: `overlapped_io` pins `ov` through completion/cancellation.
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
    let deadline = Instant::now() + timeout;
    pipe_io::write_message(
        pipe,
        || stop.load(Ordering::Acquire) || Instant::now() >= deadline,
        None,
        "incomplete worker pipe write",
        value,
    )
}

pub(crate) fn recv_worker_message<T: serde::de::DeserializeOwned>(
    pipe: &File,
    stop: &AtomicBool,
    timeout: Option<Duration>,
) -> Result<T, ServiceError> {
    let deadline = timeout.map(|d| Instant::now() + d);
    pipe_io::read_message(
        pipe,
        || stop.load(Ordering::Acquire) || deadline.is_some_and(|end| Instant::now() >= end),
        None,
        "invalid worker pipe message",
        "trailing worker pipe data",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_receive_notice_snapshot_compatibility_and_redaction() {
        let mut reply: WorkerReply = serde_json::from_value(serde_json::json!({
            "res": "snapshot", "port": 41730, "unattendedPinConfigured": false,
            "allowUacControl": false, "pendingApprovals": []
        }))
        .unwrap();
        let empty = serde_json::to_value(&reply).unwrap();
        assert!(empty.get("recentReceives").is_none());
        let WorkerReply::Snapshot(snapshot) = &mut reply else {
            panic!("expected snapshot");
        };
        assert!(snapshot.active_dns_suffix.is_none());
        snapshot.active_dns_suffix = Some("private.ts.net".into());
        snapshot.recent_receives.push(WorkerReceive {
            user_sid: "test-owner".into(),
            windows_session: 7,
            id: "opaque".into(),
            saved_name: "private.txt".into(),
            size_bytes: 42,
            expires_at_tick: Some(1234),
        });
        let debug = format!("{reply:?}");
        assert!(!debug.contains("test-owner") && !debug.contains("private.txt"));
        assert!(!debug.contains("private.ts.net"));
        let mut value = serde_json::to_value(&reply).unwrap();
        assert_eq!(value["recentReceives"][0]["windowsSession"], 7);
        assert_eq!(value["recentReceives"][0]["expiresAtTick"], 1234);
        let round_trip: WorkerReply = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(round_trip, reply);
        value["recentReceives"][0]
            .as_object_mut()
            .unwrap()
            .remove("expiresAtTick");
        let WorkerReply::Snapshot(legacy) = serde_json::from_value(value).unwrap() else {
            unreachable!()
        };
        assert_eq!(legacy.recent_receives[0].expires_at_tick, None);
    }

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
                &WorkerCommand::WakeListener,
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
                    body: WorkerCommand::Shutdown {
                        cause: HostStop::Restart,
                    },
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
                let out = WorkerReply::Snapshot(Box::new(WorkerSnapshot {
                    bind_ip: Some("100.64.0.9".into()),
                    port: 41730,
                    unattended_pin_configured: true,
                    host_fingerprint_sha256: Some("a".repeat(64)),
                    allow_uac_control: true,
                    allow_hevc: false,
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
                        pause: None,
                        host_curtain_active: false,
                        origin_auth_mode: None,
                        otp_verified: false,
                    }),
                    active_network: Some("work".into()),
                    active_dns_suffix: Some("office.ts.net".into()),
                    pending_approvals: vec![],
                    recent_receives: vec![],
                    not_receiving: None,
                }));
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
            WorkerReply::Snapshot(s) if s.allow_uac_control && s.unattended_pin_configured
                && s.active_network.as_deref() == Some("work")
                && s.active_dns_suffix.as_deref() == Some("office.ts.net")
        ));
    }
}

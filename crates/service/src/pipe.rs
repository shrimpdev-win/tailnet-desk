use super::{
    build_pipe_sddl, caller, pipe_io, query_active_console_session_id, requests,
    PipeSecurityConfig, ServiceError,
};
use std::{
    fs::{File, OpenOptions},
    os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle},
    },
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread::{self, sleep},
    time::{Duration, Instant},
};
#[cfg(test)]
use tailnet_desk_protocol::{encode_ipc_message, MAX_IPC_MESSAGE_BYTES};
use tailnet_desk_protocol::{ErrorCode, ServiceIpcRequest, ServiceIpcResponse, PIPE_NAME};
use windows::{
    core::HSTRING,
    Win32::{
        Foundation::{LocalFree, ERROR_ACCESS_DENIED, ERROR_PIPE_BUSY, HANDLE, HLOCAL},
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
            },
            PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
        },
        Storage::FileSystem::{
            FILE_FLAGS_AND_ATTRIBUTES, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED,
            PIPE_ACCESS_DUPLEX, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, WRITE_DAC,
        },
        System::{
            Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, SetNamedPipeHandleState,
                PIPE_READMODE_MESSAGE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_MESSAGE, PIPE_WAIT,
            },
            IO::OVERLAPPED,
        },
    },
};

use super::helper::EPOCH;
use windows::Win32::{
    Security::{SetKernelObjectSecurity, DACL_SECURITY_INFORMATION},
    System::{
        Pipes::{GetNamedPipeServerProcessId, GetNamedPipeServerSessionId},
        Services::*,
    },
};

fn verify_service(pipe: HANDLE) -> Result<(), ServiceError> {
    let (mut pid, mut session, mut needed) = (0, 0, 0);
    let mut status = SERVICE_STATUS_PROCESS::default();
    // SAFETY: Query the connected instance and compare it to the live SCM
    // registration. The aligned status record is valid for the entire query.
    unsafe {
        GetNamedPipeServerSessionId(pipe, &mut session)?;
        GetNamedPipeServerProcessId(pipe, &mut pid)?;
        let manager = OpenSCManagerW(None, None, SC_MANAGER_CONNECT)?;
        let opened = OpenServiceW(
            manager,
            &HSTRING::from(super::SERVICE_NAME),
            SERVICE_QUERY_STATUS,
        );
        let _ = CloseServiceHandle(manager);
        let service = opened?;
        let bytes = std::slice::from_raw_parts_mut(
            std::ptr::addr_of_mut!(status).cast::<u8>(),
            size_of_val(&status),
        );
        let result =
            QueryServiceStatusEx(service, SC_STATUS_PROCESS_INFO, Some(bytes), &mut needed);
        let _ = CloseServiceHandle(service);
        result?;
    }
    if session != 0
        || pid == 0
        || pid != status.dwProcessId
        || status.dwCurrentState != SERVICE_RUNNING
    {
        return Err(ServiceError::AccessDenied(
            "unverified service instance".into(),
        ));
    }
    Ok(())
}

enum Limit {
    Deadline(Instant),
    Session(u64, Option<Instant>),
}
impl Limit {
    fn expired(&self) -> bool {
        match self {
            Self::Deadline(end) => Instant::now() >= *end,
            Self::Session(epoch, retry) => {
                EPOCH.load(Ordering::Acquire) != *epoch
                    || retry.is_some_and(|at| Instant::now() >= at)
            }
        }
    }
}

const TIMEOUT: Duration = Duration::from_secs(5);
/// Generous finite ceiling for `ConfigureFirewall` helper IPC reads (strictly > 45s
/// parent timeout so slow COM operations stay tracked, yet bounded against hung pipes).
const FIREWALL_IPC_MAX_WAIT: Duration = Duration::from_secs(180);
const PIPE_STOP_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(10);
/// What Windows reserves per direction. A longer message waits for its reader.
const BUFFER: u32 = 64 * 1024 + 4;

fn pipe_error(e: impl std::fmt::Display) -> ServiceError {
    ServiceError::PipeIo(e.to_string())
}

fn validate_name(name: &str) -> Result<(), ServiceError> {
    if name.encode_utf16().count() <= 256
        && name.strip_prefix(r"\\.\pipe\").is_some_and(|leaf| {
            !leaf.is_empty() && !leaf.contains(['\\', '/', '\0']) && !matches!(leaf, "." | "..")
        })
    {
        Ok(())
    } else {
        Err(ServiceError::AccessDenied(
            "expected a local pipe name".into(),
        ))
    }
}

fn handle(file: &File) -> HANDLE {
    HANDLE(file.as_raw_handle())
}

fn set_message_read_mode(pipe: &File) -> Result<(), ServiceError> {
    // SAFETY: The opened handle has FILE_WRITE_ATTRIBUTES and the mode is live.
    unsafe {
        SetNamedPipeHandleState(handle(pipe), Some(&PIPE_READMODE_MESSAGE), None, None)?;
    }
    Ok(())
}

const CANCELLED_MSG: &str = "pipe operation cancelled or timed out";

// Pin the OVERLAPPED record, event and caller's buffers until completion,
// including the cancellation race.
fn operation(
    pipe: &File,
    stop: &AtomicBool,
    limit: Limit,
    start: impl FnOnce(HANDLE, *mut OVERLAPPED) -> windows::core::Result<()>,
) -> Result<u32, ServiceError> {
    pipe_io::overlapped_io(
        pipe,
        || stop.load(Ordering::Acquire) || limit.expired(),
        Some(CANCELLED_MSG),
        start,
    )
}

fn receive_with_limit<T: serde::de::DeserializeOwned>(
    pipe: &File,
    stop: &AtomicBool,
    limit: Limit,
) -> Result<T, ServiceError> {
    pipe_io::read_message(
        pipe,
        || stop.load(Ordering::Acquire) || limit.expired(),
        Some(CANCELLED_MSG),
        "invalid pipe message",
        "trailing pipe message data",
    )
}

fn receive<T: serde::de::DeserializeOwned>(
    pipe: &File,
    stop: &AtomicBool,
    timeout: Duration,
) -> Result<T, ServiceError> {
    receive_with_limit(pipe, stop, Limit::Deadline(Instant::now() + timeout))
}

#[cfg(test)]
fn decode_frame<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, ServiceError> {
    pipe_io::decode_frame(bytes, "invalid pipe message", "trailing pipe message data")
}

fn send<T: serde::Serialize>(
    pipe: &File,
    stop: &AtomicBool,
    value: &T,
) -> Result<(), ServiceError> {
    let deadline = Instant::now() + TIMEOUT;
    pipe_io::write_message(
        pipe,
        || stop.load(Ordering::Acquire) || Instant::now() >= deadline,
        Some(CANCELLED_MSG),
        "incomplete pipe write",
        value,
    )
}

/// How long to wait for the answer. A change that was made must not be reported as
/// failed because the PC is busy, so only plain queries keep the short limit.
fn answer_timeout(req: &ServiceIpcRequest) -> Duration {
    use ServiceIpcRequest as Request;
    match req {
        // Allow for status, rule creation, readback and bounded rollback.
        Request::ConfigureFirewall { .. } => Duration::from_secs(35),
        Request::GetStatus
        | Request::QueryDesktop
        | Request::SendSas { .. }
        | Request::GetHostSnapshot
        | Request::RefreshPreLoginStatus
        | Request::GetSecurityLog
        | Request::GetDiagSummary
        | Request::GetTotpStatus
        | Request::ListOneTimeCodes
        | Request::GetSettingsAccess
        | Request::GetSettingsProtection => TIMEOUT,
        // Allow for a host worker launch, PIN KDF derivation and Tailscale.
        _ => Duration::from_secs(15),
    }
}

pub struct ServiceIpcClient {
    pipe_name: String,
}

impl ServiceIpcClient {
    pub fn new(pipe_name: impl Into<String>) -> Self {
        Self {
            pipe_name: pipe_name.into(),
        }
    }
    pub fn default_pipe() -> Self {
        Self::new(PIPE_NAME)
    }
    pub fn request(&self, req: &ServiceIpcRequest) -> Result<ServiceIpcResponse, ServiceError> {
        self.request_with_receive_timeout(req, answer_timeout(req))
    }

    /// Sends a request with bounded connect/send timeouts, then waits up to
    /// `FIREWALL_IPC_MAX_WAIT` (180s) for the service response or pipe close.
    /// Used by the elevated `ConfigureFirewall` helper so slow COM mutations stay
    /// synchronized with parent tracking without risking an indefinite pipe hang.
    pub fn request_until_response(
        &self,
        req: &ServiceIpcRequest,
    ) -> Result<ServiceIpcResponse, ServiceError> {
        self.request_with_receive_timeout(req, FIREWALL_IPC_MAX_WAIT)
    }

    /// `None`: the service has the request and gave no answer, so it may still carry it out.
    pub(crate) fn request_change(
        &self,
        req: &ServiceIpcRequest,
    ) -> Result<Option<ServiceIpcResponse>, ServiceError> {
        let pipe = self.start_request(req)?;
        Ok(receive(&pipe, &AtomicBool::new(false), answer_timeout(req)).ok())
    }

    fn request_with_receive_timeout(
        &self,
        req: &ServiceIpcRequest,
        receive_timeout: Duration,
    ) -> Result<ServiceIpcResponse, ServiceError> {
        let pipe = self.start_request(req)?;
        // Start the receive deadline only after connect and send succeed (F-001).
        receive(&pipe, &AtomicBool::new(false), receive_timeout)
    }

    fn start_request(&self, req: &ServiceIpcRequest) -> Result<File, ServiceError> {
        validate_name(&self.pipe_name)?;

        let stop = AtomicBool::new(false);
        if super::is_running_as_system() && self.pipe_name != PIPE_NAME && !cfg!(test) {
            return Err(ServiceError::AccessDenied(
                "custom SYSTEM pipe forbidden".into(),
            ));
        }
        let mut options = OpenOptions::new();
        options
            .access_mode(super::CLIENT_ACCESS)
            .custom_flags(FILE_FLAG_OVERLAPPED.0)
            .security_qos_flags((SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION).0);
        let deadline = Instant::now() + TIMEOUT;
        let pipe = loop {
            match options.open(&self.pipe_name) {
                Ok(file) => break file,
                Err(e)
                    if e.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32)
                        && Instant::now() < deadline =>
                {
                    sleep(POLL)
                }
                Err(e) => return Err(pipe_error(e)),
            }
        };
        if self.pipe_name == PIPE_NAME {
            verify_service(handle(&pipe))?;
        }
        set_message_read_mode(&pipe)?;
        send(&pipe, &stop, req)?;
        Ok(pipe)
    }
}

pub struct ServiceIpcServer {
    name: String,
    pipe: File,
    sddl: String,
    security: PipeSecurityConfig,
    console: bool,
    epoch: u64,
    retry_sid: Option<Instant>,
}

fn create(name: &str, sddl: &str, first: bool) -> Result<File, ServiceError> {
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    let mut mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
    if name == PIPE_NAME {
        mode |= FILE_FLAGS_AND_ATTRIBUTES(WRITE_DAC.0);
    }
    if first {
        mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    // SAFETY: The OS copies the descriptor during creation. Preserve the
    // original error across LocalFree and transfer a successful handle once.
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
            mode,
            PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            24,
            BUFFER,
            BUFFER,
            0,
            Some(&attrs),
        );
        let error = pipe.is_invalid().then(std::io::Error::last_os_error);
        let _ = LocalFree(HLOCAL(descriptor.0));
        if let Some(e) = error {
            if first && e.raw_os_error() == Some(ERROR_ACCESS_DENIED.0 as i32) {
                return Err(ServiceError::PipeSquatted);
            }
            return Err(pipe_error(e));
        }
        Ok(File::from_raw_handle(pipe.0))
    }
}

fn exchange(
    pipe: File,
    security: &PipeSecurityConfig,
    stop: &AtomicBool,
    epoch: u64,
) -> Result<(), ServiceError> {
    let req: requests::PipeRequest = receive(&pipe, stop, TIMEOUT)?;
    if stop.load(Ordering::Acquire) {
        return Ok(());
    }
    let auth = caller::identify(handle(&pipe)).and_then(|client| {
        let scope = client.authorize(security, query_active_console_session_id(), &req.0)?;
        Ok((scope, client))
    });
    if stop.load(Ordering::Acquire) {
        return Ok(());
    }
    let mut response = if let Some((scope, client)) =
        auth.ok().filter(|_| epoch == EPOCH.load(Ordering::Acquire))
    {
        // Admin scope alone identifies neither the user nor the logon session.
        let recipient =
            (security.allowed_user_sid.as_ref() == Some(&client.sid)).then_some(&client);
        let run = || scope.with_request(|| requests::from_pipe(&req.0, recipient));
        if crate::settings_access::void_without_caller(&req.0) {
            let client = pipe.try_clone().map_err(pipe_error)?;
            caller::while_asked(move || caller::client_waits(&client), run)
        } else {
            run()
        }
    } else {
        ServiceIpcResponse::Error {
            code: ErrorCode::Unauthorized,
            message: "client identity or permission denied".into(),
        }
    };
    if stop.load(Ordering::Acquire) {
        return Ok(());
    }
    if let ServiceIpcResponse::HostSnapshot {
        recent_receives, ..
    } = &mut response
    {
        // The worker exchange can outlast a user switch.
        if epoch != EPOCH.load(Ordering::Acquire) {
            recent_receives.clear();
        }
    }
    send(&pipe, stop, &response)?;
    // Closing the instance lets its peer drain pending data without an
    // unbounded FlushFileBuffers or a premature DisconnectNamedPipe.
    Ok(())
}

impl ServiceIpcServer {
    // A non-elevated test process cannot create another instance under the
    // production DACL. Exercise real message I/O and caller checks on one.
    #[cfg(test)]
    pub(super) fn serve_test_connection(self, stop: &AtomicBool) -> Result<(), ServiceError> {
        operation(
            &self.pipe,
            stop,
            Limit::Deadline(Instant::now() + TIMEOUT),
            |h, ov| {
                // SAFETY: operation owns the event and waits before returning.
                unsafe { ConnectNamedPipe(h, Some(ov)) }
            },
        )?;
        exchange(self.pipe, &self.security, stop, self.epoch)
    }
    pub fn new(
        pipe_name: impl Into<String>,
        security: PipeSecurityConfig,
    ) -> Result<Self, ServiceError> {
        let name = pipe_name.into();
        validate_name(&name)?;
        let sddl = build_pipe_sddl(&security)?;
        let pipe = create(&name, &sddl, true)?;
        Ok(Self {
            name,
            pipe,
            sddl,
            security,
            console: false,
            epoch: EPOCH.load(Ordering::Acquire),
            retry_sid: None,
        })
    }

    pub fn sddl(&self) -> &str {
        &self.sddl
    }

    pub fn console_server() -> Result<Self, ServiceError> {
        let epoch = EPOCH.load(Ordering::Acquire);
        let mut server = Self::new(
            PIPE_NAME,
            PipeSecurityConfig {
                allowed_user_sid: caller::active_user_sid(),
                ..Default::default()
            },
        )?;
        server.console = true;
        server.epoch = epoch;
        server.schedule_sid_retry();
        Ok(server)
    }

    // A logon notification can precede the availability of the user's token.
    // Retain the restricted DACL and retry even if no client can connect yet.
    fn schedule_sid_retry(&mut self) {
        self.retry_sid = self
            .security
            .allowed_user_sid
            .is_none()
            .then(|| Instant::now() + Duration::from_secs(2));
    }

    fn refresh_session(&mut self) -> Result<(), ServiceError> {
        if !Limit::Session(self.epoch, self.retry_sid).expired() {
            return Ok(());
        }
        let epoch = EPOCH.load(Ordering::Acquire);
        if self.console {
            let sid = caller::active_user_sid();
            if self.security.allowed_user_sid != sid {
                self.replace_console_access(sid)?;
            }
            self.schedule_sid_retry();
        }
        self.epoch = epoch;
        Ok(())
    }

    fn replace_console_access(&mut self, sid: Option<String>) -> Result<(), ServiceError> {
        let security = PipeSecurityConfig {
            allowed_user_sid: sid,
            ..self.security.clone()
        };
        let sddl = build_pipe_sddl(&security)?;
        let mut sd = PSECURITY_DESCRIPTOR::default();
        // SAFETY: Update the pipe object in place so the name never lapses.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                &HSTRING::from(sddl.as_str()),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )?;
            let result = SetKernelObjectSecurity(handle(&self.pipe), DACL_SECURITY_INFORMATION, sd);
            let _ = LocalFree(HLOCAL(sd.0));
            result?;
        }
        self.security = security;
        self.sddl = sddl;
        Ok(())
    }

    fn recover_listener(&mut self, stop: &AtomicBool, mut error: ServiceError) {
        // Disconnect the failed client immediately. Retain the server handle
        // until replacement so an unprivileged process cannot claim our name.
        // SAFETY: No overlapped operation remains pending on this instance.
        unsafe {
            let _ = DisconnectNamedPipe(handle(&self.pipe));
        }
        while !stop.load(Ordering::Acquire) {
            tracing::warn!(%error, "retrying service pipe listener");
            sleep(Duration::from_millis(100));
            if stop.load(Ordering::Acquire) {
                break;
            }
            match self
                .refresh_session()
                .and_then(|()| create(&self.name, &self.sddl, false))
            {
                Ok(next) => {
                    self.pipe = next;
                    break;
                }
                Err(e) => error = e,
            }
        }
    }

    pub fn serve_until(&mut self, stop: &AtomicBool) -> Result<(), ServiceError> {
        struct SignalStopOnDrop(Arc<AtomicBool>);
        impl Drop for SignalStopOnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }

        let worker_stop = Arc::new(AtomicBool::new(false));
        let _worker_stop_guard = SignalStopOnDrop(worker_stop.clone());
        let mut workers: Vec<thread::JoinHandle<()>> = Vec::new();
        while !stop.load(Ordering::Acquire) {
            reap_finished_workers(&mut workers);
            if workers.len() >= 8 {
                sleep(POLL);
                continue;
            }
            if let Err(error) = self.refresh_session() {
                self.recover_listener(stop, error);
                continue;
            }
            let accepted_epoch = self.epoch;
            let result = operation(
                &self.pipe,
                stop,
                Limit::Session(self.epoch, self.retry_sid),
                |h, ov| {
                    // SAFETY: operation keeps the overlapped record alive.
                    unsafe { ConnectNamedPipe(h, Some(ov)) }
                },
            );
            if stop.load(Ordering::Acquire) {
                break;
            }
            let next = match self
                .refresh_session()
                .and_then(|()| create(&self.name, &self.sddl, false))
            {
                Ok(next) => next,
                Err(error) => {
                    self.recover_listener(stop, error);
                    continue;
                }
            };
            let connected = std::mem::replace(&mut self.pipe, next);
            if let Err(e) = result {
                tracing::debug!(error=%e,"pipe connection closed");
                continue;
            }
            if self.epoch != accepted_epoch {
                continue;
            }
            let security = self.security.clone();
            let epoch = self.epoch;
            let child_stop = worker_stop.clone();
            let worker = thread::Builder::new()
                .name("svc-pipe".into())
                .spawn(move || {
                    if let Err(err) = exchange(connected, &security, &child_stop, epoch) {
                        tracing::debug!(error=%err,"pipe exchange closed");
                    }
                });
            track_worker(&mut workers, worker);
        }

        // Propagate stop to active workers and drain within a bounded window so a
        // wedged synchronous COM/Tailscale CLI dispatch cannot hang service shutdown.
        worker_stop.store(true, Ordering::Release);
        let remaining = drain_workers(&mut workers, PIPE_STOP_DRAIN_TIMEOUT);
        if remaining > 0 {
            tracing::warn!(remaining, "pipe workers still draining during service stop");
        }
        Ok(())
    }
}

fn reap_finished_workers(workers: &mut Vec<thread::JoinHandle<()>>) {
    let mut i = 0;
    while i < workers.len() {
        if workers[i].is_finished() {
            let handle = workers.swap_remove(i);
            let _ = handle.join();
        } else {
            i += 1;
        }
    }
}

fn drain_workers(workers: &mut Vec<thread::JoinHandle<()>>, timeout: Duration) -> usize {
    let deadline = Instant::now() + timeout;
    loop {
        reap_finished_workers(workers);
        if workers.is_empty() || Instant::now() >= deadline {
            return workers.len();
        }
        sleep(POLL);
    }
}

fn track_worker(
    workers: &mut Vec<thread::JoinHandle<()>>,
    worker: std::io::Result<thread::JoinHandle<()>>,
) {
    match worker {
        Ok(handle) => workers.push(handle),
        Err(error) => {
            // The failed closure drops the connected pipe. Keep the replacement
            // listener open and back off before accepting another client.
            tracing::warn!(%error, "pipe worker unavailable");
            sleep(POLL);
        }
    }
}

#[test]
fn failed_worker_start_preserves_capacity_for_the_next_client() {
    let mut workers = Vec::new();
    track_worker(&mut workers, Err(std::io::Error::other("spawn failed")));
    assert!(workers.is_empty());
    track_worker(&mut workers, thread::Builder::new().spawn(|| {}));
    assert_eq!(workers.len(), 1);
    workers.pop().unwrap().join().unwrap();
}

#[test]
fn drain_workers_joins_fast_workers_and_bounds_blocked_workers() {
    let release = Arc::new(AtomicBool::new(false));
    let fast_started = Arc::new(AtomicBool::new(false));
    let fast_flag = fast_started.clone();
    let blocker_flag = release.clone();
    let mut workers = vec![
        thread::Builder::new()
            .spawn(move || {
                fast_flag.store(true, Ordering::Release);
            })
            .unwrap(),
        thread::Builder::new()
            .spawn(move || {
                while !blocker_flag.load(Ordering::Acquire) {
                    sleep(Duration::from_millis(10));
                }
            })
            .unwrap(),
    ];
    // Wait until the fast worker has actually been scheduled under heavy parallel test load.
    let spin_deadline = Instant::now() + Duration::from_secs(2);
    while !fast_started.load(Ordering::Acquire) && Instant::now() < spin_deadline {
        sleep(Duration::from_millis(5));
    }
    let started = Instant::now();
    let remaining = drain_workers(&mut workers, Duration::from_millis(150));
    assert_eq!(remaining, 1);
    assert!(started.elapsed() < Duration::from_secs(2));
    release.store(true, Ordering::Release);
    assert_eq!(drain_workers(&mut workers, Duration::from_secs(2)), 0);
}

#[cfg(test)]
#[test]
fn missing_sid_interrupts_idle_listener_without_another_logon() {
    let epoch = EPOCH.load(Ordering::Acquire);
    assert!(Limit::Session(epoch, Some(Instant::now())).expired());
    assert!(!Limit::Session(epoch, Some(Instant::now() + TIMEOUT)).expired());
    assert!(!Limit::Session(epoch, None).expired());
    assert!(Limit::Session(epoch.wrapping_sub(1), None).expired());
}

#[cfg(test)]
#[test]
fn invalid_frames_never_echo_payloads() {
    let invalid = serde_json::json!({"op": "private-test-value"});
    let bytes = encode_ipc_message(&invalid).unwrap();
    for frame in [&bytes[..], &bytes[..3]] {
        let Err(error) = decode_frame::<requests::PipeRequest>(frame) else {
            panic!("invalid frame accepted");
        };
        assert!(!error.to_string().contains("private-test-value"));
    }
    let mut bytes = encode_ipc_message(&ServiceIpcRequest::SetUnattendedPin {
        enabled: true,
        pin: Some("private-test-value".into()),
    })
    .unwrap();
    assert!(decode_frame::<requests::PipeRequest>(&bytes).is_ok());
    bytes.push(0);
    assert!(decode_frame::<requests::PipeRequest>(&bytes).is_err());
}

#[cfg(test)]
#[test]
fn idle_connection_does_not_block_second_client() {
    // In this process only, the test runner owns both server and clients.
    // Grant its owner the server rights on an unrelated, random test name.
    let name = format!(
        r"\\.\pipe\TailnetDesk-Parallel-{:032x}",
        rand::random::<u128>()
    );
    let sddl = "D:P(A;;GA;;;OW)".to_owned();
    let pipe = create(&name, &sddl, true).unwrap();
    let mut server = ServiceIpcServer {
        name: name.clone(),
        pipe,
        sddl,
        security: PipeSecurityConfig::default(),
        console: false,
        epoch: EPOCH.load(Ordering::Acquire),
        retry_sid: None,
    };
    let stop = AtomicBool::new(false);
    thread::scope(|scope| {
        let idle = OpenOptions::new()
            .access_mode(super::CLIENT_ACCESS)
            .security_qos_flags((SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION).0)
            .open(&name)
            .unwrap();
        let worker = scope.spawn(|| server.serve_until(&stop));
        let before = Instant::now();
        let response = ServiceIpcClient::new(name).request(&ServiceIpcRequest::GetStatus);
        stop.store(true, Ordering::Release);
        drop(idle);
        worker.join().unwrap().unwrap();
        // Default policy denies a non-admin even though the test ACL permits access.
        assert!(matches!(
            response.unwrap(),
            ServiceIpcResponse::Status { .. }
                | ServiceIpcResponse::Error {
                    code: ErrorCode::Unauthorized,
                    ..
                }
        ));
        assert!(before.elapsed() < TIMEOUT);
    });
}

#[cfg(test)]
#[test]
fn changes_get_more_time_than_queries() {
    use ServiceIpcRequest as Request;
    for req in [
        Request::SetPreLoginAccess {
            enabled: true,
            state: None,
        },
        Request::UnlockSettings {
            pin: None,
            otp: None,
            pause: None,
        },
        Request::RecoverSettingsProtection {
            clear_credentials: false,
        },
        Request::SetAllowHevc { enabled: true },
        Request::SetHostEnabled {
            enabled: true,
            initial_options: None,
            state: None,
        },
    ] {
        assert_eq!(answer_timeout(&req), Duration::from_secs(15), "{req:?}");
    }
    for req in [Request::GetStatus, Request::GetHostSnapshot] {
        assert_eq!(answer_timeout(&req), TIMEOUT, "{req:?}");
    }
}

#[cfg(test)]
#[test]
fn the_longest_message_passes_through_the_smaller_pipe_buffer() {
    let name = format!(r"\\.\pipe\TailnetDesk-Long-{:032x}", rand::random::<u128>());
    let server = create(&name, "D:P(A;;GA;;;OW)", true).unwrap();
    let client = OpenOptions::new()
        .access_mode(super::CLIENT_ACCESS)
        .custom_flags(FILE_FLAG_OVERLAPPED.0)
        .open(&name)
        .unwrap();
    set_message_read_mode(&client).unwrap();
    let stop = AtomicBool::new(false);
    let text = "a".repeat(MAX_IPC_MESSAGE_BYTES - 2);
    thread::scope(|scope| {
        let sent = scope.spawn(|| send(&server, &stop, &text));
        assert!(receive::<String>(&client, &stop, TIMEOUT).unwrap() == text);
        sent.join().unwrap().unwrap();
    });
}

#[cfg(test)]
#[test]
fn pipe_exhaustion_recovers_without_releasing_the_name() {
    let name = format!(
        r"\\.\pipe\TailnetDesk-Retry-{:032x}",
        rand::random::<u128>()
    );
    let sddl = "D:P(A;;GA;;;OW)".to_owned();
    let mut server = ServiceIpcServer {
        pipe: create(&name, &sddl, true).unwrap(),
        name: name.clone(),
        sddl: sddl.clone(),
        security: PipeSecurityConfig::default(),
        console: false,
        epoch: EPOCH.load(Ordering::Acquire),
        retry_sid: None,
    };
    let mut instances: Vec<_> = (1..24)
        .map(|_| create(&name, &sddl, false).unwrap())
        .collect();
    let failed = create(&name, &sddl, false).unwrap_err();
    let stop = AtomicBool::new(false);
    let old = server.pipe.as_raw_handle() as usize;
    thread::scope(|scope| {
        let recovery = scope.spawn(|| server.recover_listener(&stop, failed));
        sleep(Duration::from_millis(150));
        assert!(create(&name, &sddl, true).is_err());
        instances.pop();
        for _ in 0..200 {
            if recovery.is_finished() {
                break;
            }
            sleep(POLL);
        }
        stop.store(true, Ordering::Release);
        recovery.join().unwrap();
    });
    assert_ne!(server.pipe.as_raw_handle() as usize, old);
}

#[cfg(test)]
#[test]
fn expired_pipe_read_cancels_cleanly_and_preserves_subsequent_messages() {
    let name = format!(
        r"\\.\pipe\TailnetDesk-Cancel-{:032x}",
        rand::random::<u128>()
    );
    let server = create(&name, "D:P(A;;GA;;;OW)", true).unwrap();
    let client = OpenOptions::new()
        .access_mode(super::CLIENT_ACCESS)
        .custom_flags(FILE_FLAG_OVERLAPPED.0)
        .open(&name)
        .unwrap();
    set_message_read_mode(&client).unwrap();
    let stop = AtomicBool::new(false);

    // An already-queued message completes even when the deadline has already elapsed.
    send(&server, &stop, &"queued").unwrap();
    let got: String = receive_with_limit(&client, &stop, Limit::Deadline(Instant::now())).unwrap();
    assert_eq!(got, "queued");

    // An idle pipe cancels cleanly on expiration without corrupting subsequent reads.
    let err =
        receive_with_limit::<String>(&client, &stop, Limit::Deadline(Instant::now())).unwrap_err();
    let ServiceError::PipeIo(detail) = err else {
        panic!("expected pipe timeout error");
    };
    assert!(detail.contains("timed out"), "{detail}");

    send(&server, &stop, &"after-cancel").unwrap();
    let next: String = receive(&client, &stop, TIMEOUT).unwrap();
    assert_eq!(next, "after-cancel");
}

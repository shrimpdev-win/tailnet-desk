//! Session 0 host controller and active-console `--host-worker` supervisor.
use super::{
    current_session, is_running_as_system, live_console, query_active_console_session_id,
    store::{self, HostConfig, HostStore, SettingsScope},
    worker_ipc::{
        accept_worker_pipe, create_worker_pipe, exchange_worker, worker_pipe_name, WorkerCommand,
        WorkerReply, WORKER_PIPE_SDDL,
    },
    ServiceError,
};
use rand::{rngs::OsRng, RngCore};
use std::{
    fs::File,
    net::Ipv4Addr,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};
use tailnet_desk_protocol::{
    ErrorCode, HostRecovery, ServiceHostOptions, ServiceIpcResponse as Response, DEFAULT_PORT,
};
use tailnet_desk_tailnet::{
    validate_tailscale_ip, CliTailscaleClient, PinCredential, TailscaleClient,
};
use windows::{
    core::{w, HSTRING, PCWSTR, PWSTR},
    Win32::{
        Foundation::{GetLastError, ERROR_NOT_ALL_ASSIGNED, HANDLE, LUID, WAIT_TIMEOUT},
        Security::{
            AdjustTokenPrivileges, DuplicateTokenEx, LookupPrivilegeValueW, SecurityImpersonation,
            SetTokenInformation, TokenPrimary, TokenSessionId, LUID_AND_ATTRIBUTES,
            SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_PRIVILEGES,
            TOKEN_ADJUST_SESSIONID, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE, TOKEN_PRIVILEGES,
            TOKEN_QUERY,
        },
        System::{
            Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock},
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
                SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
                JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            },
            Threading::{
                CreateProcessAsUserW, GetCurrentProcess, OpenProcessToken, ResumeThread,
                TerminateProcess, WaitForSingleObject, CREATE_NO_WINDOW, CREATE_SUSPENDED,
                CREATE_UNICODE_ENVIRONMENT, PROCESS_INFORMATION, STARTUPINFOW,
            },
        },
    },
};

static GLOBAL_HOST_MANAGER: OnceLock<Arc<HostManager>> = OnceLock::new();

pub fn install_global_manager(manager: Arc<HostManager>) {
    let _ = GLOBAL_HOST_MANAGER.set(manager);
}

pub(crate) fn global_manager() -> Option<&'static Arc<HostManager>> {
    GLOBAL_HOST_MANAGER.get()
}

fn raw_handle(h: &OwnedHandle) -> HANDLE {
    HANDLE(h.as_raw_handle())
}

fn random_nonce_hex() -> Result<String, ServiceError> {
    let mut bytes = [0u8; 16];
    OsRng
        .try_fill_bytes(&mut bytes)
        .map_err(|e| ServiceError::Win32(e.to_string()))?;
    let mut out = String::with_capacity(32);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    Ok(out)
}

struct LaunchPrivilege<'a> {
    token: &'a OwnedHandle,
    previous: TOKEN_PRIVILEGES,
}

impl Drop for LaunchPrivilege<'_> {
    fn drop(&mut self) {
        if self.previous.PrivilegeCount != 0 {
            // SAFETY: The token outlives this guard and previous holds the single saved entry.
            let restored = unsafe {
                AdjustTokenPrivileges(
                    raw_handle(self.token),
                    false,
                    Some(&self.previous),
                    0,
                    None,
                    None,
                )
                .is_ok()
                    && GetLastError() != ERROR_NOT_ALL_ASSIGNED
            };
            if !restored {
                tracing::warn!("worker launch privilege restoration failed");
            }
        }
    }
}

fn enable_privilege(
    token: &OwnedHandle,
    name: PCWSTR,
) -> Result<LaunchPrivilege<'_>, ServiceError> {
    let mut luid = LUID::default();
    let mut guard = LaunchPrivilege {
        token,
        previous: TOKEN_PRIVILEGES::default(),
    };
    let mut returned = 0;
    // SAFETY: name is static and both privilege buffers contain one entry.
    unsafe {
        LookupPrivilegeValueW(None, name, &mut luid)?;
        let privs = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        AdjustTokenPrivileges(
            raw_handle(token),
            false,
            Some(&privs),
            size_of_val(&guard.previous) as u32,
            Some(&mut guard.previous),
            Some(&mut returned),
        )?;
        if GetLastError() == ERROR_NOT_ALL_ASSIGNED {
            return Err(ServiceError::AccessDenied(
                "required worker launch privilege unavailable".into(),
            ));
        }
    }
    Ok(guard)
}

struct RunningWorker {
    _job: OwnedHandle,
    process: OwnedHandle,
    pipe: File,
    session_id: u32,
    console_missing_since: Option<Instant>,
    consecutive_failures: u8,
    seq: u64,
}

// Only keep an existing process during a short WTS transition. The worker
// independently blocks I/O until the physical console has been verified.
fn keep_worker(expected: u32, active: u32, missing: &mut Option<Instant>, now: Instant) -> bool {
    if matches!(active, 0 | u32::MAX) {
        return now.duration_since(*missing.get_or_insert(now)) < Duration::from_secs(2);
    }
    *missing = None;
    expected == active
}

impl RunningWorker {
    fn is_alive(&self) -> bool {
        // SAFETY: process handle is owned for the lifetime of RunningWorker.
        unsafe { WaitForSingleObject(raw_handle(&self.process), 0) == WAIT_TIMEOUT }
    }
}

fn launch_host_worker(session: u32, stop: &AtomicBool) -> Result<RunningWorker, ServiceError> {
    launch_on_desktop(session, stop, r"winsta0\default").or_else(|err| {
        if stop.load(Ordering::Acquire) || query_active_console_session_id() != session {
            return Err(err);
        }
        launch_on_desktop(session, stop, r"winsta0\winlogon")
    })
}

fn launch_on_desktop(
    session: u32,
    stop: &AtomicBool,
    desktop_name: &str,
) -> Result<RunningWorker, ServiceError> {
    let denied = || ServiceError::AccessDenied("host worker launch unavailable".into());
    if !is_running_as_system() || current_session() != Some(0) || !live_console(session) {
        return Err(denied());
    }
    let exe = tailnet_desk_tailnet::installed_service_path().map_err(|_| denied())?;
    let path = exe.to_str().ok_or_else(denied)?;
    if !std::env::current_exe()
        .map_err(|_| denied())?
        .to_string_lossy()
        .eq_ignore_ascii_case(path)
    {
        return Err(denied());
    }

    let nonce = random_nonce_hex()?;
    let pipe_name = worker_pipe_name(&nonce)?;
    let pipe = create_worker_pipe(&pipe_name, WORKER_PIPE_SDDL)?;

    let mut command: Vec<u16> = format!("\"{path}\" --host-worker {nonce}")
        .encode_utf16()
        .chain([0])
        .collect();
    let mut desktop: Vec<u16> = desktop_name.encode_utf16().chain([0]).collect();
    let start = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        lpDesktop: PWSTR(desktop.as_mut_ptr()),
        ..Default::default()
    };
    let dir = HSTRING::from(exe.parent().ok_or_else(denied)?.as_os_str());
    let mut info = PROCESS_INFORMATION::default();
    let mut env = std::ptr::null_mut();

    // SAFETY: Duplicates the LocalSystem token into the target active console session,
    // starts the child suspended inside a kill-on-close Job Object, and verifies its PID
    // on the SYSTEM-only control pipe.
    let (job, child, child_pid) = unsafe {
        let mut proc_token_raw = HANDLE::default();
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_ADJUST_PRIVILEGES,
            &mut proc_token_raw,
        )?;
        let proc_token = OwnedHandle::from_raw_handle(proc_token_raw.0);

        let _tcb = enable_privilege(&proc_token, w!("SeTcbPrivilege"))?;
        let _assign = enable_privilege(&proc_token, w!("SeAssignPrimaryTokenPrivilege"))?;
        let _quota = enable_privilege(&proc_token, w!("SeIncreaseQuotaPrivilege"))?;
        let _impersonate = enable_privilege(&proc_token, w!("SeImpersonatePrivilege"))?;

        let mut primary_raw = HANDLE::default();
        DuplicateTokenEx(
            raw_handle(&proc_token),
            TOKEN_QUERY
                | TOKEN_DUPLICATE
                | TOKEN_ASSIGN_PRIMARY
                | TOKEN_ADJUST_DEFAULT
                | TOKEN_ADJUST_SESSIONID,
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut primary_raw,
        )?;
        let primary = OwnedHandle::from_raw_handle(primary_raw.0);

        SetTokenInformation(
            raw_handle(&primary),
            TokenSessionId,
            std::ptr::addr_of!(session).cast(),
            size_of::<u32>() as u32,
        )?;

        let job = OwnedHandle::from_raw_handle(CreateJobObjectW(None, None)?.0);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags =
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
        SetInformationJobObject(
            raw_handle(&job),
            JobObjectExtendedLimitInformation,
            std::ptr::addr_of!(limits).cast(),
            size_of_val(&limits) as u32,
        )?;

        if session != query_active_console_session_id() {
            return Err(denied());
        }

        CreateEnvironmentBlock(&mut env, raw_handle(&primary), false)?;
        let spawned = CreateProcessAsUserW(
            raw_handle(&primary),
            &HSTRING::from(path),
            PWSTR(command.as_mut_ptr()),
            None,
            None,
            false,
            CREATE_NO_WINDOW | CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT,
            Some(env),
            &dir,
            &start,
            &mut info,
        );
        let _ = DestroyEnvironmentBlock(env);
        spawned?;

        let child = OwnedHandle::from_raw_handle(info.hProcess.0);
        let thread = OwnedHandle::from_raw_handle(info.hThread.0);
        if let Err(err) = AssignProcessToJobObject(raw_handle(&job), raw_handle(&child)) {
            let _ = TerminateProcess(raw_handle(&child), 1);
            return Err(err.into());
        }
        if ResumeThread(raw_handle(&thread)) == u32::MAX {
            let _ = TerminateProcess(raw_handle(&child), 1);
            return Err(denied());
        }
        (job, child, info.dwProcessId)
    };

    accept_worker_pipe(
        &pipe,
        Some(raw_handle(&child)),
        Some(child_pid),
        stop,
        Duration::from_secs(10),
    )?;

    Ok(RunningWorker {
        _job: job,
        process: child,
        pipe,
        session_id: session,
        console_missing_since: None,
        consecutive_failures: 0,
        seq: 0,
    })
}

fn valid_approval_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn verify_tailscale_ready() -> Result<(String, Ipv4Addr), ServiceError> {
    let status = CliTailscaleClient::new()
        .status()
        .map_err(|_| ServiceError::Win32("Tailscale is unavailable".into()))?;
    if !status.installed || !status.running {
        return Err(ServiceError::Win32("Tailscale is offline".into()));
    }
    let ip_text = status
        .self_ip
        .as_deref()
        .ok_or_else(|| ServiceError::Win32("Tailscale IPv4 address unavailable".into()))?;
    let ip: Ipv4Addr = ip_text
        .parse()
        .map_err(|_| ServiceError::Win32("invalid Tailscale IPv4 address".into()))?;
    validate_tailscale_ip(ip)
        .map_err(|_| ServiceError::Win32("Tailscale IPv4 validation failed".into()))?;
    let host_name = status
        .self_host_name
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "tailnet-desk".into());
    Ok((host_name, ip))
}

#[derive(Default)]
struct HostTransition {
    generation: u64,
    pending_reset: bool,
}

pub struct HostManager {
    store: HostStore,
    config: Mutex<HostConfig>,
    confirm_enabled: AtomicBool,
    replace_pin: AtomicBool,
    worker: Mutex<Option<RunningWorker>>,
    lifecycle: Mutex<()>,
    transition: Mutex<HostTransition>,
    wake_lock: Mutex<u64>,
    wake_cv: Condvar,
    stop_flag: AtomicBool,
}

impl HostManager {
    pub fn new(store: HostStore) -> Self {
        let (mut config, recovery) = store.startup_config();
        if store.device_reset_pending().unwrap_or(true) {
            config.enabled = false;
        }
        Self {
            store,
            config: Mutex::new(config),
            confirm_enabled: AtomicBool::new(recovery.enable_host),
            replace_pin: AtomicBool::new(recovery.reset_pin),
            worker: Mutex::new(None),
            lifecycle: Mutex::new(()),
            transition: Mutex::default(),
            wake_lock: Mutex::new(0),
            wake_cv: Condvar::new(),
            stop_flag: AtomicBool::new(false),
        }
    }

    pub fn system_default() -> Result<Self, ServiceError> {
        Ok(Self::new(HostStore::system_default()?))
    }

    pub fn store(&self) -> &HostStore {
        &self.store
    }

    pub fn allow_uac_control(&self) -> bool {
        if self.store.is_system_store() {
            store::check_uac_control_policy()
        } else {
            self.config
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .options
                .allow_uac_control
        }
    }

    pub fn wake(&self) {
        if let Ok(mut seq) = self.wake_lock.lock() {
            *seq = seq.wrapping_add(1);
            self.wake_cv.notify_all();
        }
    }

    pub(super) fn has_live_worker(&self) -> bool {
        // Never block the SCM callback on an in-flight pipe exchange.
        self.worker
            .try_lock()
            .is_ok_and(|g| g.as_ref().is_some_and(RunningWorker::is_alive))
    }

    fn is_enabled(&self) -> bool {
        self.config
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .enabled
    }

    fn worker_exchange(&self, cmd: &WorkerCommand, timeout: Duration) -> Option<WorkerReply> {
        let mut guard = self.worker.lock().unwrap_or_else(|e| e.into_inner());
        let worker = guard.as_mut()?;
        if !worker.is_alive() {
            guard.take();
            drop(guard);
            self.wake();
            return None;
        }
        let result = exchange_worker(&worker.pipe, &self.stop_flag, &mut worker.seq, cmd, timeout);
        match result {
            Ok(reply) => {
                worker.consecutive_failures = 0;
                Some(reply)
            }
            Err(_) => {
                worker.consecutive_failures += 1;
                if worker.consecutive_failures >= 3 || !worker.is_alive() {
                    guard.take();
                    drop(guard);
                    self.wake();
                }
                None
            }
        }
    }

    // Called under lifecycle, covering both the disk write and the live update.
    fn sync_security(&self, command: WorkerCommand, detail: &str) -> Response {
        let mut guard = self.worker.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(worker) = guard.as_mut() {
            if !worker.is_alive() {
                guard.take();
                self.wake();
            } else if matches!(
                exchange_worker(
                    &worker.pipe,
                    &self.stop_flag,
                    &mut worker.seq,
                    &command,
                    Duration::from_secs(3)
                ),
                Ok(WorkerReply::Ack { ok: true, .. })
            ) {
                worker.consecutive_failures = 0;
            } else {
                // Close the kill-on-close job immediately, without waiting for another IPC reply.
                let failed = guard.take();
                drop(guard);
                drop(failed);
                self.wake();
                return Response::Error {
                    code: ErrorCode::Internal,
                    message:
                        "Settings saved but worker update unconfirmed. Worker stopped for reload."
                            .into(),
                };
            }
        }
        Response::Ack {
            ok: true,
            detail: detail.into(),
        }
    }

    fn stop_worker(&self) {
        let worker = self.worker.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(mut worker) = worker {
            let _ = exchange_worker(
                &worker.pipe,
                &AtomicBool::new(false),
                &mut worker.seq,
                &WorkerCommand::Shutdown,
                Duration::from_millis(800),
            );
            // SAFETY: Wait briefly for graceful worker teardown before Job Object drop.
            unsafe {
                let _ = WaitForSingleObject(raw_handle(&worker.process), 800);
            }
        }
    }

    fn ensure_worker_running(&self, stop: &AtomicBool) -> Result<(), ServiceError> {
        if !is_running_as_system() || current_session() != Some(0) {
            return Ok(());
        }
        let _guard = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        if !self.is_enabled() || stop.load(Ordering::Acquire) {
            self.stop_worker();
            return Ok(());
        }
        let active_session = query_active_console_session_id();
        let needs_restart = {
            let mut guard = self.worker.lock().unwrap_or_else(|e| e.into_inner());
            !guard.as_mut().is_some_and(|w| {
                w.is_alive()
                    && keep_worker(
                        w.session_id,
                        active_session,
                        &mut w.console_missing_since,
                        Instant::now(),
                    )
            })
        };
        if !needs_restart {
            return Ok(());
        }
        if !live_console(active_session) {
            self.stop_worker();
            return Err(ServiceError::AccessDenied(
                "no active console session".into(),
            ));
        }
        self.stop_worker();
        let launched = launch_host_worker(active_session, stop)?;
        {
            let mut guard = self.worker.lock().unwrap_or_else(|e| e.into_inner());
            *guard = Some(launched);
        }
        Ok(())
    }

    /// Supervises `--host-worker` in Session 0 until `stop` becomes true.
    pub fn monitor(&self, stop: &AtomicBool) {
        if !is_running_as_system() || current_session() != Some(0) {
            return;
        }
        let mut backoff_ms = 500u64;
        let mut last_session = query_active_console_session_id();
        while !stop.load(Ordering::Acquire) {
            let before = *self.wake_lock.lock().unwrap_or_else(|e| e.into_inner());
            let session = query_active_console_session_id();
            if session != last_session {
                backoff_ms = 500;
                last_session = session;
            }
            let wait_for = if self.is_enabled() {
                match self.ensure_worker_running(stop) {
                    Ok(()) => {
                        backoff_ms = 500;
                        Duration::from_millis(300)
                    }
                    Err(_) => {
                        let d = Duration::from_millis(backoff_ms);
                        backoff_ms = (backoff_ms * 2).min(5_000);
                        d
                    }
                }
            } else {
                let _guard = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
                self.stop_worker();
                backoff_ms = 500;
                Duration::from_millis(300)
            };
            let seq_guard = self.wake_lock.lock().unwrap_or_else(|e| e.into_inner());
            let _ = self.wake_cv.wait_timeout_while(seq_guard, wait_for, |seq| {
                *seq == before && !stop.load(Ordering::Acquire)
            });
        }
        self.stop_flag.store(true, Ordering::Release);
        let _guard = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        self.stop_worker();
    }

    pub fn get_host_snapshot(&self) -> Response {
        let enabled = self.is_enabled();
        let allow_uac_control = self.allow_uac_control();
        let allow_host_curtain = self
            .config
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .options
            .allow_host_curtain;
        // Sample the active user and expiry after any blocking worker exchange.
        let access = || {
            let (devices, reauthorize_devices) = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .and_then(|elapsed| self.store.device_access_with_notice(elapsed.as_secs()).ok())
                .map(|(list, notice)| (Some(Box::new(list)), notice))
                .unwrap_or_default();
            let recovery = HostRecovery {
                enable_host: !enabled && self.confirm_enabled.load(Ordering::Acquire),
                reset_pin: self.replace_pin.load(Ordering::Acquire),
                reauthorize_devices,
            };
            (devices, recovery)
        };
        if enabled {
            if let Some(WorkerReply::Snapshot {
                bind_ip,
                port,
                unattended_pin_configured,
                host_fingerprint_sha256,
                active_session,
                pending_approvals,
                ..
            }) = self.worker_exchange(&WorkerCommand::GetSnapshot, Duration::from_secs(3))
            {
                let (device_access, recovery) = access();
                return Response::HostSnapshot {
                    enabled: true,
                    bind_ip,
                    port,
                    unattended_pin_configured,
                    host_fingerprint_sha256,
                    allow_uac_control,
                    allow_host_curtain,
                    active_session,
                    pending_approvals,
                    device_access,
                    recovery,
                };
            }
        }
        let (device_access, recovery) = access();
        Response::HostSnapshot {
            enabled,
            bind_ip: None,
            port: DEFAULT_PORT,
            unattended_pin_configured: self.store.has_pin(),
            host_fingerprint_sha256: self.store.load_fingerprint(),
            allow_uac_control,
            allow_host_curtain,
            active_session: None,
            pending_approvals: Vec::new(),
            device_access,
            recovery,
        }
    }

    pub fn set_host_enabled(&self, enabled: bool) -> Response {
        self.set_host_enabled_with_options(enabled, None)
    }

    pub(crate) fn set_host_enabled_with_options(
        &self,
        enabled: bool,
        initial_options: Option<&ServiceHostOptions>,
    ) -> Response {
        self.set_enabled_with(enabled, initial_options, || {
            if is_running_as_system() && current_session() == Some(0) {
                verify_tailscale_ready().map(Some)
            } else {
                Ok(None)
            }
        })
    }

    fn set_enabled_with(
        &self,
        enabled: bool,
        initial_options: Option<&ServiceHostOptions>,
        probe: impl FnOnce() -> Result<Option<(String, Ipv4Addr)>, ServiceError>,
    ) -> Response {
        if !enabled {
            let Ok(caller) = self.store.write_scope() else {
                return scope_conflict(None);
            };
            let mut transition = self.transition.lock().unwrap_or_else(|e| e.into_inner());
            transition.generation = transition.generation.wrapping_add(1);
            // Stop the listener even when either data store is busy or read-only.
            let persisted = {
                let mut cfg = self.config.lock().unwrap_or_else(|e| e.into_inner());
                cfg.enabled = false;
                // Stopping a host never transfers ownership of its settings.
                self.store.scoped_config().and_then(|stored| {
                    let scope = preserved_options_scope(stored).unwrap_or(caller);
                    persist_with_scope(scope, || self.store.save_config(&cfg))
                })
            };
            if persisted.is_ok() {
                self.confirm_enabled.store(false, Ordering::Release);
            }
            {
                let _guard = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
                self.stop_worker();
            }
            self.wake();
            transition.pending_reset = self.store.retire_after_stop().is_err();
            if transition.pending_reset {
                return Self::device_error();
            }
            return if persisted.is_ok() {
                Response::Ack {
                    ok: true,
                    detail: "host disabled".into(),
                }
            } else {
                Response::Error {
                    code: ErrorCode::Internal,
                    message: "failed to persist host configuration".into(),
                }
            };
        }
        let owner = || Ok(preserved_options_scope(self.store.scoped_config()?));
        self.activate_with(
            initial_options,
            probe,
            || Self::activation_scope(&self.store, owner, SettingsScope::active_console),
            |next| self.store.save_config(next),
        )
    }

    fn activate_with(
        &self,
        initial_options: Option<&ServiceHostOptions>,
        probe: impl FnOnce() -> Result<Option<(String, Ipv4Addr)>, ServiceError>,
        activation_scope: impl Fn() -> Result<(SettingsScope, bool), Box<Response>>,
        save: impl FnOnce(&HostConfig) -> Result<(), ServiceError>,
    ) -> Response {
        let mut transition = self.transition.lock().unwrap_or_else(|e| e.into_inner());
        // Reject a conflicting principal before changing device state or probing.
        let options_before_probe = {
            let cfg = self.config.lock().unwrap_or_else(|e| e.into_inner());
            if let Err(error) = activation_scope() {
                return *error;
            }
            (!cfg.enabled).then(|| cfg.options.clone())
        };
        if transition.pending_reset && self.store.invalidate_device_grants().is_err()
            || self.store.finish_device_reset().is_err()
        {
            return Self::device_error();
        }
        transition.pending_reset = false;
        // Rejected requests must not supersede a valid probe already in flight.
        transition.generation = transition.generation.wrapping_add(1);
        let generation = transition.generation;
        // A stop must not wait on the CLI or be undone by an old probe.
        drop(transition);
        let ready = match probe() {
            Ok(value) => value,
            Err(_) => {
                return Response::Error {
                    code: ErrorCode::Internal,
                    message: "Tailscale is offline or unavailable".into(),
                }
            }
        };
        let transition = self.transition.lock().unwrap_or_else(|e| e.into_inner());
        if transition.generation != generation {
            return Response::Ack {
                ok: false,
                detail: "host request superseded".into(),
            };
        }
        if let Some((host_name, ip)) = ready {
            if self.store.load_or_create_identity(&host_name, ip).is_err() {
                return Response::Error {
                    code: ErrorCode::Internal,
                    message: "failed to prepare host key".into(),
                };
            }
        }

        // Serialize persistence and worker updates with SetHostOptions and worker startup.
        let _guard = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        let live_update = {
            let mut cfg = self.config.lock().unwrap_or_else(|e| e.into_inner());
            // An explicit settings edit can complete while the CLI is running.
            let (scope, takeover) = match activation_scope() {
                Ok(value) => value,
                Err(error) => return *error,
            };
            // Never promote console preferences to machine-wide authority.
            let mut next = cfg.clone();
            if takeover {
                next.options = initial_options
                    .cloned()
                    .unwrap_or_else(store::default_host_options);
            } else if let Some(options) = initial_options
                .filter(|_| !cfg.enabled && options_before_probe.as_ref() == Some(&cfg.options))
            {
                next.options = options.clone();
            }
            next.enabled = true;
            if persist_with_scope(scope, || save(&next)).is_err() {
                return Response::Error {
                    code: ErrorCode::Internal,
                    message: "failed to persist host configuration".into(),
                };
            }
            let update = (takeover && cfg.enabled).then(|| next.options.clone());
            *cfg = next;
            self.confirm_enabled.store(false, Ordering::Release);
            update
        };

        // The two desktop launch attempts can outlast a request. The supervisor
        // owns startup and reports actual listener readiness through bind_ip.
        self.wake();
        if let Some(options) = live_update {
            return self.sync_security(WorkerCommand::UpdateOptions { options }, "host enabled");
        }
        Response::Ack {
            ok: true,
            detail: "host enabled".into(),
        }
    }

    fn activation_scope(
        store: &HostStore,
        read_owner: impl FnOnce() -> Result<Option<SettingsScope>, ServiceError>,
        active_console: impl FnOnce() -> Option<SettingsScope>,
    ) -> Result<(SettingsScope, bool), Box<Response>> {
        let caller = store.write_scope().map_err(|_| scope_conflict(None))?;
        let preserved = read_owner().map_err(|_| Response::Error {
            code: ErrorCode::Internal,
            message: "failed to read host configuration".into(),
        })?;
        // Only explicit activation may transfer a console-owned host to Admin.
        match caller {
            SettingsScope::Admin => {
                Ok((caller, matches!(preserved, Some(SettingsScope::Console(_)))))
            }
            SettingsScope::LocalUser if preserved.is_none() => Ok((caller, false)),
            SettingsScope::Console(_)
                if (preserved.is_none() || preserved == Some(caller))
                    && active_console() == Some(caller) =>
            {
                Ok((caller, false))
            }
            _ => Err(Box::new(scope_conflict(preserved))),
        }
    }

    pub fn set_unattended_pin(&self, enabled: bool, pin: Option<&str>) -> Response {
        let _guard = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        let credential = if enabled {
            let Some(raw) = pin.filter(|p| (6..=64).contains(&p.len())) else {
                return Response::Error {
                    code: ErrorCode::Unauthorized,
                    message: "invalid PIN policy".into(),
                };
            };
            let Ok(cred) = PinCredential::from_pin(raw) else {
                return Response::Error {
                    code: ErrorCode::Unauthorized,
                    message: "invalid PIN policy".into(),
                };
            };
            Some(cred)
        } else {
            None
        };
        let Ok(_devices) = self.store.invalidate_device_grants() else {
            return Self::device_error();
        };
        if let Some(cred) = credential {
            if self.store.save_pin(&cred).is_err() {
                return Response::Error {
                    code: ErrorCode::Internal,
                    message: "failed to persist PIN configuration".into(),
                };
            }
        } else if self.store.clear_pin().is_err() {
            return Response::Error {
                code: ErrorCode::Internal,
                message: "failed to clear PIN configuration".into(),
            };
        }

        self.replace_pin.store(false, Ordering::Release);
        self.sync_security(WorkerCommand::ReloadPin, "unattended access updated")
    }

    fn device_error() -> Response {
        Response::Error {
            code: ErrorCode::Internal,
            message: "Device access update failed".into(),
        }
    }

    pub fn set_remember_policy(&self, enabled: bool) -> Response {
        let _guard = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        match self.store.set_remember_policy(enabled) {
            Ok(()) => Response::Ack {
                ok: true,
                detail: "Device access policy updated".into(),
            },
            Err(_) => Self::device_error(),
        }
    }

    pub fn revoke_remembered_device(&self, id: &str) -> Response {
        let _guard = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        match self.store.revoke_remembered_device(id) {
            Ok(()) => Response::Ack {
                ok: true,
                detail: "Device access revoked".into(),
            },
            Err(_) => Self::device_error(),
        }
    }

    pub fn respond_approval(&self, request_id: &str, allow: bool, remember: bool) -> Response {
        if !valid_approval_id(request_id) {
            return Response::Ack {
                ok: false,
                detail: "invalid approval identifier".into(),
            };
        }
        match self.worker_exchange(
            &WorkerCommand::RespondApproval {
                request_id: request_id.to_owned(),
                allow,
                remember,
            },
            Duration::from_secs(3),
        ) {
            Some(WorkerReply::Ack { ok, detail }) => Response::Ack { ok, detail },
            Some(WorkerReply::Error { message }) => Response::Error {
                code: ErrorCode::Internal,
                message,
            },
            _ => Response::Ack {
                ok: false,
                detail: "no pending approval".into(),
            },
        }
    }

    pub fn disconnect_host_session(&self) -> Response {
        self.session_command(WorkerCommand::Disconnect)
    }

    pub fn set_host_privacy_paused(&self, paused: bool) -> Response {
        self.session_command(WorkerCommand::SetPrivacyPaused { paused })
    }

    fn session_command(&self, command: WorkerCommand) -> Response {
        match self.worker_exchange(&command, Duration::from_secs(3)) {
            Some(WorkerReply::Ack { ok, detail }) => Response::Ack { ok, detail },
            Some(WorkerReply::Error { message }) => Response::Error {
                code: ErrorCode::Internal,
                message,
            },
            _ => Response::Ack {
                ok: false,
                detail: "no active session".into(),
            },
        }
    }

    pub fn set_host_options(&self, options: ServiceHostOptions) -> Response {
        let sync_policy = self.store.is_system_store() && is_running_as_system();
        self.set_host_options_with_policy(
            options,
            || self.store.write_scope(),
            || Ok(preserved_options_scope(self.store.scoped_config()?)),
            |next| self.store.save_config(next),
            sync_policy,
            store::set_uac_control_policy,
        )
    }

    #[cfg(test)]
    fn set_host_options_with(
        &self,
        options: ServiceHostOptions,
        read_caller: impl FnOnce() -> Result<SettingsScope, ServiceError>,
        read_scope: impl FnOnce() -> Result<Option<SettingsScope>, ServiceError>,
        save: impl FnMut(&HostConfig) -> Result<(), ServiceError>,
    ) -> Response {
        self.set_host_options_with_policy(options, read_caller, read_scope, save, false, |_| Ok(()))
    }

    #[allow(clippy::too_many_arguments)]
    fn set_host_options_with_policy(
        &self,
        options: ServiceHostOptions,
        read_caller: impl FnOnce() -> Result<SettingsScope, ServiceError>,
        read_scope: impl FnOnce() -> Result<Option<SettingsScope>, ServiceError>,
        mut save: impl FnMut(&HostConfig) -> Result<(), ServiceError>,
        sync_policy: bool,
        write_policy: impl FnOnce(bool) -> Result<(), ServiceError>,
    ) -> Response {
        let _guard = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        {
            let mut cfg = self.config.lock().unwrap_or_else(|e| e.into_inner());
            let caller = match read_caller() {
                Ok(scope) => scope,
                Err(_) => {
                    return Response::Error {
                        code: ErrorCode::Unauthorized,
                        message: "unauthorized to modify host options".into(),
                    };
                }
            };
            let preserved = match read_scope() {
                Ok(scope) => scope,
                Err(_) => {
                    return Response::Error {
                        code: ErrorCode::Internal,
                        message: "failed to read host configuration".into(),
                    };
                }
            };
            let Some((write_scope, keep_enabled)) = resolve_options_write_scope(caller, preserved)
            else {
                return scope_conflict(preserved);
            };
            let prev_config = cfg.clone();
            let prev_policy = if self.store.is_system_store() {
                store::check_uac_control_policy()
            } else {
                cfg.options.allow_uac_control
            };
            let mut next = cfg.clone();
            if !keep_enabled {
                next.enabled = false;
            }
            next.options = options.clone();
            if persist_with_scope(write_scope, || save(&next)).is_err() {
                return Response::Error {
                    code: ErrorCode::Internal,
                    message: "failed to persist host options".into(),
                };
            }
            if sync_policy
                && options.allow_uac_control != prev_policy
                && write_policy(options.allow_uac_control).is_err()
            {
                let _ = persist_with_scope(preserved.unwrap_or(write_scope), || save(&prev_config));
                return Response::Error {
                    code: ErrorCode::Internal,
                    message: "failed to update UAC control policy".into(),
                };
            }
            *cfg = next;
        }
        self.sync_security(
            WorkerCommand::UpdateOptions { options },
            "host options updated",
        )
    }
}

fn scope_conflict(owner: Option<SettingsScope>) -> Response {
    Response::Error {
        code: ErrorCode::Unauthorized,
        message: match owner {
            Some(SettingsScope::Admin) => "administrator required for host configuration",
            Some(SettingsScope::Console(_)) => "host configuration belongs to another account",
            _ => "unauthorized to modify host options",
        }
        .into(),
    }
}

fn preserved_options_scope(stored: Option<(SettingsScope, HostConfig)>) -> Option<SettingsScope> {
    match stored {
        Some((scope @ (SettingsScope::Admin | SettingsScope::Console(_)), _)) => Some(scope),
        _ => None,
    }
}

/// Authorize cross-principal `SetHostOptions` writes and return `(scope_to_persist, keep_enabled)`.
///
/// - Stored `Admin` config: only an `Admin` caller may modify it.
/// - Stored `Console(owner)` config: `Admin` or the same `Console(owner)` may modify it,
///   preserving `Console(owner)` so `Admin` option edits never escalate `enabled` to `Admin`.
/// - Missing/unscoped config on a system store: persists under the caller's scope with `enabled = false`.
fn resolve_options_write_scope(
    caller: SettingsScope,
    preserved: Option<SettingsScope>,
) -> Option<(SettingsScope, bool)> {
    match (caller, preserved) {
        (SettingsScope::LocalUser, None) => Some((SettingsScope::LocalUser, true)),
        (SettingsScope::Admin, Some(SettingsScope::Admin)) => Some((SettingsScope::Admin, true)),
        (SettingsScope::Admin, Some(SettingsScope::Console(owner))) => {
            Some((SettingsScope::Console(owner), true))
        }
        (SettingsScope::Console(caller_id), Some(SettingsScope::Console(owner_id)))
            if caller_id == owner_id =>
        {
            Some((SettingsScope::Console(owner_id), true))
        }
        (caller @ (SettingsScope::Admin | SettingsScope::Console(_)), None) => {
            Some((caller, false))
        }
        _ => None,
    }
}

fn persist_with_scope<T>(scope: SettingsScope, save: impl FnOnce() -> T) -> T {
    match scope {
        SettingsScope::Admin | SettingsScope::Console(_) => scope.with_request(save),
        SettingsScope::LocalUser | SettingsScope::Unbound => save(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker_ipc::{
        connect_worker_pipe, recv_worker_message, send_worker_message, Envelope,
    };
    use std::path::PathBuf;
    use SettingsScope::{Admin, Console};

    fn temp_manager(tag: &str) -> (PathBuf, HostManager) {
        let dir =
            std::env::temp_dir().join(format!("tnd-svc-mgr-{tag}-{:016x}", rand::random::<u64>()));
        let store = HostStore::for_dir(dir.clone(), false);
        (dir, HostManager::new(store))
    }

    #[test]
    fn console_transition_only_tolerates_short_unknown_periods() {
        let start = Instant::now();
        let mut missing = None;
        let mut keep =
            |id, millis| keep_worker(5, id, &mut missing, start + Duration::from_millis(millis));
        assert!(keep(u32::MAX, 0));
        assert!(keep(0, 1900));
        assert!(keep(5, 1910));
        assert!(keep(0, 2000));
        assert!(!keep(6, 2010));
        assert!(keep(u32::MAX, 3000));
        assert!(!keep(0, 5000));
    }

    #[test]
    fn activation_applies_offline_preferences_and_preserves_an_edit_during_probe() {
        let (dir, manager) = temp_manager("initial");
        let initial = ServiceHostOptions::default();
        assert!(!initial.share_clipboard_to_viewer);
        assert!(matches!(
            manager.set_host_enabled_with_options(true, Some(&initial)),
            Response::Ack { ok: true, .. }
        ));
        assert_eq!(manager.store.load_config().unwrap().options, initial);
        let offline = store::default_host_options();
        assert!(matches!(
            manager.set_host_enabled_with_options(true, Some(&offline)),
            Response::Ack { ok: true, .. }
        ));
        assert_eq!(manager.store.load_config().unwrap().options, initial);
        assert!(matches!(
            manager.set_host_enabled(false),
            Response::Ack { ok: true, .. }
        ));
        assert!(matches!(
            manager.set_host_enabled_with_options(true, Some(&offline)),
            Response::Ack { ok: true, .. }
        ));
        assert_eq!(manager.store.load_config().unwrap().options, offline);
        assert!(matches!(
            manager.set_host_enabled(false),
            Response::Ack { ok: true, .. }
        ));
        let edited = ServiceHostOptions {
            cleanup_temp_vdd_on_disconnect: true,
            ..initial.clone()
        };
        let reply = manager.set_enabled_with(true, Some(&initial), || {
            assert!(matches!(
                manager.set_host_options(edited.clone()),
                Response::Ack { ok: true, .. }
            ));
            Ok(None)
        });
        assert!(matches!(reply, Response::Ack { ok: true, .. }));
        assert_eq!(manager.store.load_config().unwrap().options, edited);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn disable_during_probe_supersedes_the_pending_enable() {
        let (dir, manager) = temp_manager("probe");
        let result = manager.set_enabled_with(true, None, || {
            assert!(manager.transition.try_lock().is_ok());
            assert!(matches!(
                manager.set_host_enabled(false),
                Response::Ack { ok: true, .. }
            ));
            Ok(None)
        });
        assert!(matches!(result, Response::Ack { ok: false, .. }));
        assert!(!manager.is_enabled());
        let _ = std::fs::remove_dir_all(dir);
    }

    fn attach_test_worker(manager: &HostManager, wait: Duration) -> File {
        use windows::Win32::System::Threading::CreateEventW;

        let name = worker_pipe_name(&random_nonce_hex().unwrap()).unwrap();
        let pipe = create_worker_pipe(&name, "D:P(A;;GA;;;OW)").unwrap();
        let client = connect_worker_pipe(&name, false, wait).unwrap();
        accept_worker_pipe(
            &pipe,
            None,
            Some(std::process::id()),
            &manager.stop_flag,
            wait,
        )
        .unwrap();
        // SAFETY: Two owned, unsignalled test events stand in for job and live process handles.
        let event = || unsafe {
            OwnedHandle::from_raw_handle(CreateEventW(None, true, false, None).unwrap().0)
        };
        *manager.worker.lock().unwrap() = Some(RunningWorker {
            _job: event(),
            process: event(),
            pipe,
            session_id: 1,
            console_missing_since: None,
            consecutive_failures: 1,
            seq: 1,
        });
        client
    }

    // Use the real system request scope without applying SYSTEM ACLs to a user's temp dir.
    fn activate_system(
        manager: &HostManager,
        owner: SettingsScope,
        active: impl Fn() -> Option<SettingsScope>,
        initial: Option<&ServiceHostOptions>,
        probe: impl FnOnce(),
    ) -> Response {
        let system = HostStore::for_dir(PathBuf::new(), true);
        let caller = system.write_scope().ok();
        manager.activate_with(
            initial,
            || {
                probe();
                Ok(None)
            },
            || HostManager::activation_scope(&system, || Ok(Some(owner)), &active),
            |next| {
                assert!(Some(system.write_scope()?) == caller);
                manager.store.save_config(next)
            },
        )
    }

    fn assert_unauthorized(reply: Response) {
        assert!(matches!(
            reply,
            Response::Error {
                code: ErrorCode::Unauthorized,
                ..
            }
        ));
    }

    #[test]
    fn admin_activation_replaces_console_options_and_syncs_live_worker() {
        let (dir, manager) = temp_manager("takeover");
        let a = Console([1; 32]);
        let b = Console([2; 32]);
        let old = HostConfig {
            enabled: true,
            options: ServiceHostOptions {
                allow_remote_vdd_control: true,
                ..Default::default()
            },
        };
        manager.store.save_config(&old).unwrap();
        *manager.config.lock().unwrap() = old;
        let initial = ServiceHostOptions::default();
        let wait = Duration::from_secs(3);
        let client = attach_test_worker(&manager, wait);
        let stop = &manager.stop_flag;
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let request: Envelope<WorkerCommand> =
                    recv_worker_message(&client, stop, Some(wait)).unwrap();
                let seq = request.seq;
                let expected = WorkerCommand::UpdateOptions {
                    options: initial.clone(),
                };
                assert_eq!(request.body, expected);
                assert_eq!(manager.store.load_config().unwrap().options, initial);
                let body = WorkerReply::Ack {
                    ok: true,
                    detail: String::new(),
                };
                send_worker_message(&client, stop, &Envelope { seq, body }, wait).unwrap();
            });
            let result = Admin
                .with_request(|| activate_system(&manager, a, || Some(b), Some(&initial), || {}));
            assert!(matches!(result, Response::Ack { ok: true, .. }));
        });
        assert!(manager.has_live_worker());
        assert_eq!(manager.config.lock().unwrap().options, initial);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn admin_activation_without_initial_options_uses_host_defaults() {
        let (dir, manager) = temp_manager("takeover-defaults");
        manager.config.lock().unwrap().options = ServiceHostOptions::default();
        let a = Console([1; 32]);
        let result = Admin.with_request(|| activate_system(&manager, a, || Some(a), None, || {}));
        assert!(matches!(result, Response::Ack { ok: true, .. }));
        assert_eq!(
            manager.store.load_config().unwrap().options,
            store::default_host_options()
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn console_activation_requires_ownership_and_a_verified_active_console() {
        let (dir, manager) = temp_manager("owner");
        let a = Console([1; 32]);
        let b = Console([2; 32]);
        for (owner, active) in [(Admin, Some(a)), (b, Some(a)), (a, Some(b)), (a, None)] {
            let probe = || panic!("unauthorized probe");
            assert_unauthorized(
                a.with_request(|| activate_system(&manager, owner, || active, None, probe)),
            );
        }
        // Losing WTS visibility during the probe must also block persistence.
        let active = std::cell::Cell::new(Some(a));
        assert_unauthorized(a.with_request(|| {
            activate_system(&manager, a, || active.get(), None, || active.set(None))
        }));
        assert!(!manager.is_enabled());
        assert!(manager.store.scoped_config().unwrap().is_none());
        let result = a.with_request(|| activate_system(&manager, a, || Some(a), None, || {}));
        assert!(matches!(result, Response::Ack { ok: true, .. }));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rejected_activation_does_not_supersede_admin_probe() {
        let (dir, manager) = temp_manager("rejected-probe");
        let a = Console([1; 32]);
        let active = || Some(a);
        let rejected = || {
            activate_system(&manager, Admin, active, None, || {
                panic!("unauthorized probe")
            })
        };
        let probe = || {
            assert_unauthorized(std::thread::scope(|s| s.spawn(rejected).join().unwrap()));
            assert_unauthorized(a.with_request(rejected));
        };
        let result = Admin.with_request(|| activate_system(&manager, Admin, active, None, probe));
        assert!(matches!(result, Response::Ack { ok: true, .. }));
        assert!(manager.store.load_config().unwrap().enabled);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn missing_principal_cannot_stop_an_enabled_host() {
        let (dir, mut manager) = temp_manager("missing-stop");
        manager.config.lock().unwrap().enabled = true;
        manager.store = HostStore::for_dir(dir.clone(), true);
        assert_unauthorized(manager.set_host_enabled(false));
        assert!(manager.is_enabled());
        assert_eq!(manager.transition.lock().unwrap().generation, 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn late_ack_and_negative_security_ack_retire_worker_and_wake_supervisor() {
        let (dir, manager) = temp_manager("delayed");
        let wait = Duration::from_secs(3);
        let client = attach_test_worker(&manager, wait);
        let stop = &manager.stop_flag;
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let request: Envelope<WorkerCommand> =
                    recv_worker_message(&client, stop, Some(wait)).unwrap();
                assert_eq!(request.seq, 2);
                assert_eq!(request.body, WorkerCommand::ReloadPin);
                for (seq, ok) in [(1, true), (2, false)] {
                    let body = WorkerReply::Ack {
                        ok,
                        detail: String::new(),
                    };
                    send_worker_message(&client, stop, &Envelope { seq, body }, wait).unwrap();
                }
            });
            assert!(matches!(
                manager.set_unattended_pin(false, None),
                Response::Error { .. }
            ));
        });
        assert!(manager.worker.lock().unwrap().is_none());
        assert_eq!(*manager.wake_lock.lock().unwrap(), 1);
        assert!(!manager.store.has_pin());
        assert!(matches!(
            manager.set_host_options(store::default_host_options()),
            Response::Ack { ok: true, .. }
        ));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn host_manager_persists_state_pin_and_options_cleanly() {
        let (dir, mgr) = temp_manager("state");
        assert!(matches!(
            mgr.get_host_snapshot(),
            Response::HostSnapshot {
                enabled: false,
                unattended_pin_configured: false,
                active_session: None,
                ..
            }
        ));

        // Weak PINs must be rejected before persistence.
        assert!(matches!(
            mgr.set_unattended_pin(true, Some("123456")),
            Response::Error {
                code: ErrorCode::Unauthorized,
                ..
            }
        ));
        assert!(matches!(
            mgr.set_unattended_pin(true, Some("111111")),
            Response::Error {
                code: ErrorCode::Unauthorized,
                ..
            }
        ));
        assert!(matches!(
            mgr.set_unattended_pin(true, None),
            Response::Error {
                code: ErrorCode::Unauthorized,
                ..
            }
        ));

        // Strong PIN persists and reflects in snapshot.
        assert!(matches!(
            mgr.set_unattended_pin(true, Some("739154")),
            Response::Ack { ok: true, .. }
        ));
        assert!(matches!(
            mgr.get_host_snapshot(),
            Response::HostSnapshot {
                unattended_pin_configured: true,
                ..
            }
        ));

        // Disabling PIN removes pin.json.
        assert!(matches!(
            mgr.set_unattended_pin(false, None),
            Response::Ack { ok: true, .. }
        ));
        assert!(matches!(
            mgr.get_host_snapshot(),
            Response::HostSnapshot {
                unattended_pin_configured: false,
                ..
            }
        ));

        // Options persist across manager reload.
        assert!(mgr.allow_uac_control());
        assert!(matches!(
            mgr.get_host_snapshot(),
            Response::HostSnapshot {
                allow_uac_control: true,
                ..
            }
        ));
        let opts = ServiceHostOptions {
            share_clipboard_to_viewer: false,
            auto_create_vdd_on_headless: true,
            allow_remote_vdd_control: true,
            cleanup_temp_vdd_on_disconnect: true,
            allow_uac_control: false,
            allow_host_curtain: true,
        };
        assert!(matches!(
            mgr.set_host_options(opts.clone()),
            Response::Ack { ok: true, .. }
        ));
        assert!(!mgr.allow_uac_control());
        assert!(matches!(
            mgr.get_host_snapshot(),
            Response::HostSnapshot {
                allow_uac_control: false,
                allow_host_curtain: true,
                ..
            }
        ));
        assert!(matches!(
            mgr.set_host_enabled(true),
            Response::Ack { ok: true, .. }
        ));

        let reloaded = HostManager::new(HostStore::for_dir(dir.clone(), false));
        assert_eq!(reloaded.store().load_config().unwrap().options, opts);
        assert!(!reloaded.allow_uac_control());
        assert!(reloaded.store().load_config().unwrap().enabled);

        assert!(matches!(
            reloaded.set_host_enabled(false),
            Response::Ack { ok: true, .. }
        ));
        assert!(!reloaded.store().load_config().unwrap().enabled);

        // Without a live worker, approval and disconnect cleanly return Ack { ok: false }.
        assert!(matches!(
            reloaded.respond_approval("req-1", true, false),
            Response::Ack { ok: false, .. }
        ));
        assert!(matches!(
            reloaded.respond_approval("../bad", true, false),
            Response::Ack { ok: false, .. }
        ));
        assert!(matches!(
            reloaded.disconnect_host_session(),
            Response::Ack { ok: false, .. }
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn disabling_stops_host_and_revokes_even_while_another_process_owns_the_book() {
        let (dir, mgr) = temp_manager("blocked-device");
        assert!(matches!(
            mgr.set_remember_policy(true),
            Response::Ack { ok: true, .. }
        ));
        assert!(matches!(
            mgr.set_host_enabled(true),
            Response::Ack { ok: true, .. }
        ));
        let guard = mgr.store.invalidate_device_grants().unwrap();
        assert!(matches!(
            mgr.set_host_enabled(false),
            Response::Ack { ok: true, .. }
        ));
        assert!(!mgr.is_enabled());
        assert!(!mgr.store.load_config().unwrap().enabled);
        let restarted = HostManager::new(mgr.store.clone());
        assert!(restarted.store.device_reset_pending().unwrap());
        assert!(restarted.store.device_access(0).is_err());
        assert!(matches!(
            restarted.set_host_enabled(true),
            Response::Error { .. }
        ));
        assert_eq!(restarted.transition.lock().unwrap().generation, 0);
        assert!(!restarted.is_enabled());
        drop(guard);
        assert!(matches!(
            restarted.set_host_enabled(true),
            Response::Ack { ok: true, .. }
        ));
        assert!(!restarted.store.device_reset_pending().unwrap());
        assert!(restarted.store.device_access(0).unwrap().devices.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn device_policy_never_enables_host_and_security_changes_retire_grants() {
        use crate::{DeviceAttempt, DeviceSession};
        use tailnet_desk_tailnet::VerifiedPeer;
        let (dir, mgr) = temp_manager("device");
        assert!(matches!(
            mgr.set_remember_policy(true),
            Response::Ack { ok: true, .. }
        ));
        assert!(!mgr.is_enabled());
        let now = 1_800_000_000;
        let peer = VerifiedPeer {
            peer_id: "viewer".into(),
            tailnet_name: "example.test".into(),
            tailscale_ip: "100.64.1.2".parse().unwrap(),
            host_name: "Example".into(),
            dns_name: String::new(),
            verified_at_unix: now,
            ttl_secs: 300,
        };
        let grant = || {
            let offer = DeviceAttempt::prepare(
                mgr.store.clone(),
                &peer,
                Some("host"),
                &"f".repeat(64),
                false,
                now,
            )
            .unwrap()
            .offer(now)
            .unwrap();
            let devices = DeviceSession::default();
            offer.accept(&devices, [1; 32], now).unwrap();
            assert!(devices.permits_resume(now));
            devices
        };
        assert!(matches!(
            mgr.set_host_enabled(true),
            Response::Ack { ok: true, .. }
        ));
        let before_pin = grant();
        assert!(matches!(
            mgr.set_unattended_pin(true, Some("824175")),
            Response::Ack { ok: true, .. }
        ));
        assert!(!before_pin.permits_resume(now));
        let before_change = grant();
        assert!(matches!(
            mgr.set_unattended_pin(true, Some("549281")),
            Response::Ack { ok: true, .. }
        ));
        assert!(!before_change.permits_resume(now));
        let before_clear = grant();
        assert!(matches!(
            mgr.set_unattended_pin(false, None),
            Response::Ack { ok: true, .. }
        ));
        assert!(!before_clear.permits_resume(now));
        let before_disable = grant();
        assert!(matches!(
            mgr.set_host_enabled(false),
            Response::Ack { ok: true, .. }
        ));
        assert!(matches!(
            mgr.set_host_enabled(true),
            Response::Ack { ok: true, .. }
        ));
        assert!(!before_disable.permits_resume(now));
        let before_revoke = grant();
        let access = mgr.store.device_access(now).unwrap();
        assert!(matches!(
            mgr.revoke_remembered_device(&access.devices[0].id),
            Response::Ack { ok: true, .. }
        ));
        assert!(!before_revoke.permits_resume(now));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn set_host_options_enforces_cross_principal_authorization_and_preserves_scope() {
        let (dir, mgr) = temp_manager("scope-preserve");
        let admin = SettingsScope::Admin;
        let console_a = SettingsScope::console("S-1-5-21-11-22-33-1001").unwrap();
        let console_b = SettingsScope::console("S-1-5-21-11-22-33-1002").unwrap();
        let enabled_cfg = HostConfig {
            enabled: true,
            options: store::default_host_options(),
        };

        // Existing Admin or Console ownership must be preserved; unscoped/LocalUser falls through.
        assert!(preserved_options_scope(Some((admin, enabled_cfg.clone()))) == Some(admin));
        assert!(preserved_options_scope(Some((console_a, enabled_cfg.clone()))) == Some(console_a));
        assert!(
            preserved_options_scope(Some((SettingsScope::LocalUser, enabled_cfg.clone())))
                .is_none()
        );
        assert!(
            preserved_options_scope(Some((SettingsScope::Unbound, enabled_cfg.clone()))).is_none()
        );
        assert!(preserved_options_scope(None).is_none());

        // Enable hosting first so `cfg.enabled == true` must remain intact during authorized edits.
        assert!(matches!(
            mgr.set_host_enabled(true),
            Response::Ack { ok: true, .. }
        ));
        let updated_opts = ServiceHostOptions {
            share_clipboard_to_viewer: false,
            auto_create_vdd_on_headless: true,
            allow_remote_vdd_control: false,
            cleanup_temp_vdd_on_disconnect: true,
            allow_uac_control: false,
            allow_host_curtain: true,
        };
        let system_probe = HostStore::for_dir(PathBuf::new(), true);

        // 1. Missing REQUEST_SCOPE on a system store fails closed with Unauthorized.
        let before_opts = mgr.config.lock().unwrap().options.clone();
        let missing = mgr.set_host_options_with(
            updated_opts.clone(),
            || system_probe.write_scope(),
            || Ok(Some(admin)),
            |_| panic!("missing principal must never reach save"),
        );
        assert!(matches!(
            missing,
            Response::Error {
                code: ErrorCode::Unauthorized,
                ..
            }
        ));
        assert_eq!(mgr.config.lock().unwrap().options, before_opts);

        // 2. Console(A) -> stored Admin MUST be rejected with Unauthorized.
        let console_on_admin = console_a.with_request(|| {
            mgr.set_host_options_with(
                updated_opts.clone(),
                || system_probe.write_scope(),
                || Ok(Some(admin)),
                |_| panic!("console user must not modify admin-owned host options"),
            )
        });
        assert!(matches!(
            console_on_admin,
            Response::Error {
                code: ErrorCode::Unauthorized,
                ..
            }
        ));
        assert_eq!(mgr.config.lock().unwrap().options, before_opts);

        // 3. Console(B) -> stored Console(A) MUST be rejected with Unauthorized.
        let other_console = console_b.with_request(|| {
            mgr.set_host_options_with(
                updated_opts.clone(),
                || system_probe.write_scope(),
                || Ok(Some(console_a)),
                |_| panic!("different console user must not modify owner's host options"),
            )
        });
        assert!(matches!(
            other_console,
            Response::Error {
                code: ErrorCode::Unauthorized,
                ..
            }
        ));
        assert_eq!(mgr.config.lock().unwrap().options, before_opts);

        // 4. Console(A) -> stored Console(A) is allowed and keeps Console(A) scope + enabled.
        let mut saw_scope = None;
        let mut saw_enabled = false;
        let same_console = console_a.with_request(|| {
            mgr.set_host_options_with(
                updated_opts.clone(),
                || system_probe.write_scope(),
                || Ok(Some(console_a)),
                |next| {
                    saw_scope = Some(system_probe.write_scope()?);
                    saw_enabled = next.enabled;
                    Ok(())
                },
            )
        });
        assert!(matches!(same_console, Response::Ack { ok: true, .. }));
        assert!(saw_scope == Some(console_a));
        assert!(saw_enabled);
        assert_eq!(mgr.config.lock().unwrap().options, updated_opts);

        // 5. Admin -> stored Console(A) is allowed and MUST preserve Console(A) scope
        //    so `enabled` is never escalated to Admin!
        saw_scope = None;
        saw_enabled = false;
        let admin_on_console = admin.with_request(|| {
            mgr.set_host_options_with(
                store::default_host_options(),
                || system_probe.write_scope(),
                || Ok(Some(console_a)),
                |next| {
                    saw_scope = Some(system_probe.write_scope()?);
                    saw_enabled = next.enabled;
                    Ok(())
                },
            )
        });
        assert!(matches!(admin_on_console, Response::Ack { ok: true, .. }));
        assert!(saw_scope == Some(console_a));
        assert!(saw_enabled);
        assert_eq!(
            mgr.config.lock().unwrap().options,
            store::default_host_options()
        );

        // 6. Admin -> stored Admin is allowed and keeps Admin scope + enabled.
        saw_scope = None;
        saw_enabled = false;
        let admin_on_admin = admin.with_request(|| {
            mgr.set_host_options_with(
                updated_opts.clone(),
                || system_probe.write_scope(),
                || Ok(Some(admin)),
                |next| {
                    saw_scope = Some(system_probe.write_scope()?);
                    saw_enabled = next.enabled;
                    Ok(())
                },
            )
        });
        assert!(matches!(admin_on_admin, Response::Ack { ok: true, .. }));
        assert!(saw_scope == Some(admin));
        assert!(saw_enabled);

        // 7. Missing/unscoped stored config (None) on a system store saves under caller scope
        //    with `enabled` forced to false.
        saw_scope = None;
        saw_enabled = true;
        let unscoped = console_a.with_request(|| {
            mgr.set_host_options_with(
                updated_opts.clone(),
                || system_probe.write_scope(),
                || Ok(None),
                |next| {
                    saw_scope = Some(system_probe.write_scope()?);
                    saw_enabled = next.enabled;
                    Ok(())
                },
            )
        });
        assert!(matches!(unscoped, Response::Ack { ok: true, .. }));
        assert!(saw_scope == Some(console_a));
        assert!(!saw_enabled);
        assert!(!mgr.is_enabled());

        // 8. Failed scope lookup fails closed without calling save or mutating in-memory options.
        let before_err = mgr.config.lock().unwrap().options.clone();
        let failed = admin.with_request(|| {
            mgr.set_host_options_with(
                store::default_host_options(),
                || system_probe.write_scope(),
                || Err(ServiceError::AccessDenied("corrupt".into())),
                |_| panic!("save must not be called when scope read fails"),
            )
        });
        assert!(matches!(
            failed,
            Response::Error {
                code: ErrorCode::Internal,
                ..
            }
        ));
        assert_eq!(mgr.config.lock().unwrap().options, before_err);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn uac_policy_sync_failure_rolls_back_config_and_preserves_previous_options() {
        let (dir, mgr) = temp_manager("uac-rollback");
        let console_a = SettingsScope::console("S-1-5-21-11-22-33-1001").unwrap();
        let system_probe = HostStore::for_dir(PathBuf::new(), true);
        let original = HostConfig {
            enabled: true,
            options: store::default_host_options(),
        };
        assert!(original.options.allow_uac_control);
        mgr.store.save_config(&original).unwrap();
        *mgr.config.lock().unwrap() = original.clone();

        let toggled_off = ServiceHostOptions {
            allow_uac_control: false,
            ..original.options.clone()
        };
        let mut saved_states = Vec::new();
        let failed = console_a.with_request(|| {
            mgr.set_host_options_with_policy(
                toggled_off.clone(),
                || system_probe.write_scope(),
                || Ok(Some(console_a)),
                |next| {
                    saved_states.push((system_probe.write_scope()?, next.clone()));
                    mgr.store.save_config(next)
                },
                true,
                |enabled| {
                    assert!(!enabled);
                    Err(ServiceError::AccessDenied("registry write failed".into()))
                },
            )
        });
        assert!(matches!(
            failed,
            Response::Error {
                code: ErrorCode::Internal,
                ..
            }
        ));
        assert_eq!(saved_states.len(), 2);
        assert!(saved_states[0].0 == console_a && !saved_states[0].1.options.allow_uac_control);
        assert!(saved_states[1].0 == console_a && saved_states[1].1 == original);
        assert_eq!(*mgr.config.lock().unwrap(), original);
        assert_eq!(mgr.store.load_config().unwrap(), original);

        // When policy sync succeeds, options and allow_uac_control update cleanly.
        let mut synced = None;
        let ok = console_a.with_request(|| {
            mgr.set_host_options_with_policy(
                toggled_off.clone(),
                || system_probe.write_scope(),
                || Ok(Some(console_a)),
                |next| mgr.store.save_config(next),
                true,
                |enabled| {
                    synced = Some(enabled);
                    Ok(())
                },
            )
        });
        assert!(matches!(ok, Response::Ack { ok: true, .. }));
        assert_eq!(synced, Some(false));
        assert!(!mgr.allow_uac_control());
        assert!(!mgr.store.load_config().unwrap().options.allow_uac_control);

        let _ = std::fs::remove_dir_all(dir);
    }
}

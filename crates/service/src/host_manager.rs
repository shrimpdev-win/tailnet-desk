//! Session 0 host controller and active-console `--host-worker` supervisor.
use super::{
    current_session,
    host_worker::ticks as worker_ticks,
    is_running_as_system, live_console,
    log_file::STATE_CHANGE,
    now_unix, query_active_console_session_id,
    settings_access::{
        access_change, apply_change, options_both_allow, AccessChange, AccessDenial,
        ActiveSessionInfo, SettingsAccessManager, SettingsGrant, UNAVAILABLE_DENIAL,
    },
    store::{self, HostConfig, HostStore, PreLoginOrigin, SettingsScope},
    worker_ipc::{
        accept_worker_pipe_unless, create_worker_pipe, exchange_worker, worker_pipe_name,
        WorkerCommand, WorkerReply, WorkerSnapshot, WORKER_PIPE_SDDL,
    },
    ServiceError,
};
use rand::{rngs::OsRng, RngCore};
use std::{
    cell::Cell,
    fs::File,
    hash::{BuildHasher, RandomState},
    net::Ipv4Addr,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering},
        Arc, Condvar, Mutex, MutexGuard, OnceLock,
    },
    thread,
    time::{Duration, Instant},
};
use tailnet_desk_protocol::{
    DefaultInboundPolicy, EffectiveInboundPolicy, ErrorCode, HostNotReceiving, HostRecovery,
    HostSettingsScope, LocalSettingsAuth, PeerInboundPolicy, PeerTagPolicy, RemoteSettingsAccess,
    SecurityLogBucket::{Access, Alert},
    ServiceHostOptions, ServiceIpcRequest as Request, ServiceIpcResponse as Response,
    SettingsAccessSnapshot, TailscaleUnattendedState, UnattendedAuthMode, DEFAULT_PORT,
};
use tailnet_desk_tailnet::{
    detect_tailscale_unattended, validate_tailscale_ip, CliTailscaleClient, PinCredential,
    TailscaleClient,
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
        UI::WindowsAndMessaging::{
            WTS_CONSOLE_CONNECT, WTS_CONSOLE_DISCONNECT, WTS_SESSION_LOGOFF, WTS_SESSION_LOGON,
        },
    },
};

static GLOBAL_HOST_MANAGER: OnceLock<Arc<HostManager>> = OnceLock::new();

/// Only the first one counts, because callbacks may already use it.
pub fn install_global_manager(manager: Arc<HostManager>) {
    if GLOBAL_HOST_MANAGER.set(manager).is_err() {
        tracing::error!("a second host manager was ignored");
    }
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
    /// The remote session in its last snapshot, which is the one that the user sees.
    seen_session: Option<String>,
    consecutive_failures: u8,
    seq: u64,
}

const WORKER_POLL: Duration = Duration::from_millis(300);

enum WorkerCheck {
    Running,
    Wait(Duration),
    Failed(ServiceError, Duration),
}

/// Keep the last successful connection outside the worker slot. A snapshot or
/// security update can remove a dead worker before the supervisor sees it.
#[derive(Default)]
struct WorkerBackoff {
    connected_at: Option<Instant>,
    retry_at: Option<Instant>,
    next_exit_delay: Duration,
    launch_delay: Duration,
}

impl WorkerBackoff {
    const STABLE: Duration = Duration::from_secs(10);

    fn next(delay: Duration) -> Duration {
        (delay * 2).clamp(Duration::from_millis(500), Duration::from_secs(5))
    }

    fn launch_failed(&mut self) -> Duration {
        self.launch_delay = Self::next(self.launch_delay);
        self.launch_delay
    }

    fn connected(&mut self, now: Instant) {
        // A long series of failures before the pipe opened separates two bursts.
        if self
            .retry_at
            .is_some_and(|at| now.saturating_duration_since(at) >= Self::STABLE)
        {
            self.next_exit_delay = Duration::ZERO;
        }
        self.launch_delay = Duration::ZERO;
        self.connected_at = Some(now);
        self.retry_at = None;
    }

    /// Called only once the old worker is gone. Recover immediately from one
    /// exit, then pace short-lived replacements. Wakes may interrupt the wait
    /// but neither count another exit nor bring its deadline forward.
    fn before_launch(&mut self, now: Instant) -> Duration {
        if let Some(connected) = self.connected_at.take() {
            if now.saturating_duration_since(connected) >= Self::STABLE {
                self.next_exit_delay = Duration::ZERO;
            }
            self.retry_at = Some(now + self.next_exit_delay);
            self.next_exit_delay = Self::next(self.next_exit_delay);
        }
        self.retry_at
            .map_or(Duration::ZERO, |at| at.saturating_duration_since(now))
    }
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

// The console watchdog can close the pipe first. In that case only a verified
// console transition justifies waiting for an unreported display addition.
fn worker_exit_wait(reply: Option<&WorkerReply>, console_lost: bool) -> Duration {
    use crate::host_worker::{DISPLAY_CLEANUP_AT_EXIT, PENDING_VDD_AT_EXIT, SHUTDOWN_PENDING_VDD};

    let cleanup = match reply {
        Some(WorkerReply::Ack { ok: true, detail }) if detail == SHUTDOWN_PENDING_VDD => {
            PENDING_VDD_AT_EXIT
        }
        Some(WorkerReply::Ack { ok: true, .. }) => DISPLAY_CLEANUP_AT_EXIT,
        None if console_lost => PENDING_VDD_AT_EXIT,
        _ => Duration::ZERO,
    };
    Duration::from_secs(2) + cleanup
}

impl RunningWorker {
    fn is_alive(&self) -> bool {
        // SAFETY: process handle is owned for the lifetime of RunningWorker.
        unsafe { WaitForSingleObject(raw_handle(&self.process), 0) == WAIT_TIMEOUT }
    }
}

/// Choose desktop launch order based on whether an interactive user is logged in.
/// Before Windows login (`has_active_user == false`, e.g. right after boot), trying
/// `winsta0\winlogon` first avoids a 10-second timeout waiting on an uninitialized
/// `winsta0\default` desktop.
fn worker_launch_desktops(has_active_user: bool) -> [&'static str; 2] {
    if has_active_user {
        [r"winsta0\default", r"winsta0\winlogon"]
    } else {
        [r"winsta0\winlogon", r"winsta0\default"]
    }
}

/// How long a starting worker may keep other requests waiting. Most starts are done by then.
const START_GRACE: Duration = Duration::from_secs(2);
/// How many starts in a row may give way to settings. The next one gets its full time, or
/// a slow worker would never start while requests keep coming.
const MAX_CUT_STARTS: usize = 2;

const NO_SESSION: &str = "no active session";
/// How long the worker may take to carry out an approval or a resume. The answer needs time as well,
/// before the user is told after 3 s that the outcome is not known.
const APPROVAL_VALID_MS: u32 = 2_500;

/// Counts a request for as long as it lives.
struct Counted<'a>(&'a AtomicUsize);

impl<'a> Counted<'a> {
    fn new(count: &'a AtomicUsize) -> Self {
        count.fetch_add(1, Ordering::AcqRel);
        Self(count)
    }
}

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn launch_host_worker(
    session: u32,
    cancelled: &dyn Fn() -> bool,
) -> Result<RunningWorker, ServiceError> {
    let [primary, fallback] = worker_launch_desktops(super::caller::active_user_sid().is_some());
    launch_on_desktop(session, cancelled, primary).or_else(|err| {
        if cancelled() || query_active_console_session_id() != session {
            return Err(err);
        }
        launch_on_desktop(session, cancelled, fallback)
    })
}

fn launch_on_desktop(
    session: u32,
    cancelled: &dyn Fn() -> bool,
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

    accept_worker_pipe_unless(
        &pipe,
        Some(raw_handle(&child)),
        Some(child_pid),
        cancelled,
        Duration::from_secs(10),
    )?;

    Ok(RunningWorker {
        _job: job,
        process: child,
        pipe,
        session_id: session,
        console_missing_since: None,
        seen_session: None,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DisarmPhase {
    WaitingForSession,
    ClearingTimer,
    StoringOff,
}

const LOGOFF_WINDOW: Duration = Duration::from_secs(12);

#[derive(Clone, Copy)]
struct ConsoleLogoff {
    session: u32,
    arrived: Instant,
    epoch: u64,
}

impl ConsoleLogoff {
    fn fresh(self, now: Instant) -> bool {
        now.checked_duration_since(self.arrived)
            .is_some_and(|age| age < LOGOFF_WINDOW)
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum ConsoleTransition {
    #[default]
    Original,
    Detached,
    Connected(u32),
}

#[derive(Default)]
struct ConsoleLogoffs {
    closed: bool,
    // Taking a notice must not allow a duplicate to restart its deadline.
    last_session: Option<u32>,
    active_epoch: Option<u64>,
    pending: Option<ConsoleLogoff>,
    // The logoff identity stays fixed across a single physical handover.
    latest_epoch: u64,
    transition: ConsoleTransition,
}

impl ConsoleLogoffs {
    fn cancel(&mut self) {
        self.pending = None;
        self.active_epoch = None;
    }

    fn observe(&mut self, event: u32, session: u32, arrived: Instant, epoch: u64) -> bool {
        use ConsoleTransition::*;
        if self.closed {
            return false;
        }
        if event == WTS_SESSION_LOGOFF && self.last_session != Some(session) {
            self.last_session = Some(session);
            self.active_epoch = Some(epoch);
            self.pending = Some(ConsoleLogoff {
                session,
                arrived,
                epoch,
            });
            self.latest_epoch = epoch;
            self.transition = Original;
            return true;
        }
        if event == WTS_SESSION_LOGON && self.last_session == Some(session) {
            self.last_session = None;
        }
        if self.active_epoch.is_some() && epoch == self.latest_epoch.wrapping_add(1) {
            self.transition = match (event, self.transition) {
                (WTS_CONSOLE_DISCONNECT, Original) if self.last_session == Some(session) => {
                    Detached
                }
                (WTS_CONSOLE_CONNECT, Original | Detached) => Connected(session),
                _ => {
                    self.cancel();
                    return false;
                }
            };
            self.latest_epoch = epoch;
        } else {
            self.cancel();
        }
        false
    }

    fn route(&self, notice: ConsoleLogoff) -> Option<(u64, ConsoleTransition)> {
        (self.active_epoch == Some(notice.epoch)).then_some((self.latest_epoch, self.transition))
    }
}

#[derive(Clone, Copy, Default)]
struct ConsoleVacancy {
    observed: Option<u32>,
    previous: Option<(u64, u32)>,
}

#[derive(Debug, PartialEq, Eq)]
enum VacancyCheck {
    Wait,
    Vacant,
    Abort,
}

impl ConsoleVacancy {
    fn sample(
        &mut self,
        original: u32,
        (epoch, transition): (u64, ConsoleTransition),
        active: u32,
        signed_in: impl FnOnce(u32) -> Option<bool>,
    ) -> VacancyCheck {
        use VacancyCheck::*;
        let previous = self.previous.take();
        if active == u32::MAX {
            return Wait;
        }
        if active == 0
            || self
                .observed
                .is_some_and(|id| id != original && id != active)
        {
            return Abort;
        }
        match transition {
            ConsoleTransition::Detached if active == original => return Wait,
            ConsoleTransition::Connected(id) if id != active => {
                return if active == original { Wait } else { Abort };
            }
            _ => {}
        }
        match signed_in(active) {
            None => Wait, // WTS has not published a live console yet.
            // The original token can outlast its own logoff notification.
            Some(true) if active == original && self.observed.is_none() => Wait,
            Some(true) => Abort,
            Some(false) => {
                self.observed = Some(active);
                self.previous = Some((epoch, active));
                if previous == self.previous {
                    Vacant
                } else {
                    Wait
                }
            }
        }
    }
}

#[derive(Default)]
struct HostTransition {
    generation: u64,
    pending_reset: bool,
    /// When hosting was last asked to turn on. A timer that had run out by then
    /// is over; one that runs out later still counts.
    requested_at: u64,
    /// The timer that `HostManager::spent_timers` counted last.
    spent_timer: u64,
}

/// The moment a request to turn hosting on arrived. It may wait after that.
#[derive(Clone, Copy)]
struct Asked {
    at: u64,
    spent_timers: u64,
    resets: u64,
    shown: Option<u64>,
}

/// A press on a switch that turns hosting on or off.
#[derive(Clone, Copy)]
pub(crate) struct Switch {
    pub(crate) on: bool,
    /// The `state` that the user saw then. Older apps do not tell it.
    pub(crate) shown: Option<u64>,
    /// `HostManager::resets` when the request came, if it had to wait since then.
    pub(crate) resets: Option<u64>,
}

impl From<bool> for Switch {
    fn from(on: bool) -> Self {
        Self {
            on,
            shown: None,
            resets: None,
        }
    }
}

/// What the options to start with depend on besides the configuration.
struct StateAt {
    /// Whose configuration is stored. `None` if that cannot be read.
    owner: Option<Option<SettingsScope>>,
    active: Option<SettingsScope>,
    now: u64,
}

impl StateAt {
    fn now(owner: Option<Option<SettingsScope>>) -> Self {
        Self {
            owner,
            active: SettingsScope::active_console(),
            now: now_unix(),
        }
    }
}

/// New options, or with `was` only those that differ from it.
pub(crate) struct OptionsChange {
    pub(crate) options: ServiceHostOptions,
    pub(crate) was: Option<ServiceHostOptions>,
    /// The state that the user saw, if it has to be the same still.
    pub(crate) state: Option<u64>,
}

impl From<ServiceHostOptions> for OptionsChange {
    fn from(options: ServiceHostOptions) -> Self {
        Self {
            options,
            was: None,
            state: None,
        }
    }
}

#[derive(Clone, Copy)]
enum HostPermission {
    Hevc(bool),
    Curtain(bool),
    AutoLock(bool),
    DisarmAt(Option<u64>),
    GhostPointer(bool),
}

/// Hosting was not turned on, because it is no longer what the user saw.
pub const STATE_CHANGED_MSG: &str = "host state changed";
/// The recovery is done, but the PIN that was damaged is good again and was kept.
pub(crate) const RECOVERY_PIN_WORKS_MSG: &str = "settings recovered, but the PIN works again";
pub(crate) const PRELOGIN_PIN_REQUIRED_MSG: &str = "unattended PIN required for pre-login access";
const TAILSCALE_UNATTENDED_CACHE_TTL: Duration = Duration::from_secs(15);
const TAILSCALE_UNATTENDED_REFRESH_COOLDOWN: Duration = Duration::from_secs(2);

#[derive(Default)]
struct TailscaleUnattendedCache {
    last: Mutex<Option<(Instant, TailscaleUnattendedState)>>,
    /// Single-flight coalescing: prevent concurrent RefreshPreLoginStatus floods
    /// from spawning overlapping SYSTEM tailscale.exe processes.
    probing: Mutex<()>,
    refreshing: AtomicBool,
}

impl TailscaleUnattendedCache {
    fn last(&self) -> MutexGuard<'_, Option<(Instant, TailscaleUnattendedState)>> {
        self.last.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn refresh(
        &self,
        min_age: Duration,
        probe: impl FnOnce() -> TailscaleUnattendedState,
    ) -> TailscaleUnattendedState {
        let _probing = self.probing.lock().unwrap_or_else(|e| e.into_inner());
        let before = *self.last();
        if let Some((_, state)) = before.filter(|(at, _)| at.elapsed() < min_age) {
            return state;
        }
        let fresh = probe();
        let mut last = self.last();
        // What was invalidated meanwhile may have changed after the probe.
        if *last == before {
            *last = Some((Instant::now(), fresh));
        }
        fresh
    }
}

pub struct HostManager {
    store: HostStore,
    /// Use `config()`, which also reads what could not be read at startup.
    config: Mutex<HostConfig>,
    /// The saved settings could not be read yet, so `config` holds defaults with
    /// hosting off. They are not what the owner chose and must not be saved.
    config_unread: AtomicBool,
    uac_checked: AtomicBool,
    /// Hosting was turned off while unread, and that still needs to be stored.
    keep_off: AtomicBool,
    confirm_enabled: AtomicBool,
    replace_pin: AtomicBool,
    worker: Mutex<Option<RunningWorker>>,
    /// Set while a worker that was taken out of `worker` is still shutting down.
    worker_stopping: AtomicBool,
    /// Use `lifecycle()`, so that a starting worker gives way. An explicit
    /// off/on can clear the retry history even between supervisor checks.
    lifecycle: Mutex<WorkerBackoff>,
    /// The console whose retries are paced. SCM must be able to invalidate
    /// it without waiting for a worker launch or shutdown under lifecycle.
    retry_console: AtomicU32,
    lifecycle_waiting: AtomicUsize,
    /// Requests to turn hosting off that have not finished.
    turning_off: AtomicUsize,
    /// How many worker starts in a row gave way to settings.
    cut_starts: AtomicUsize,
    /// Whether the last start of a worker failed. The reason itself is in the log.
    start_failed: AtomicBool,
    transition: Mutex<HostTransition>,
    /// Writers hold transition and lifecycle. Snapshots already hold config,
    /// so they must be able to read this without taking transition in reverse.
    pending_disarm: Mutex<Option<(u64, DisarmPhase)>>,
    /// How many timers have ended hosting, or were dropped because it was off.
    spent_timers: AtomicU64,
    /// Resets of the settings protection.
    resets: AtomicU64,
    wake_lock: Mutex<u64>,
    wake_cv: Condvar,
    console_logoffs: Mutex<ConsoleLogoffs>,
    logoff_ready: Condvar,
    pending_listener_wake: AtomicBool,
    tailscale_unattended: Arc<TailscaleUnattendedCache>,
    settings_access: SettingsAccessManager,
    /// Serialize unlocks, tag policy commits and resumes. A concurrent unlock
    /// must not restore a viewer's lease after it has been invalidated.
    unlock_or_resume: Mutex<()>,
    #[cfg(test)]
    unlock_waiting_turn: AtomicU64,
    /// Makes the number of a state from what belongs to it, in another way after each start.
    state_key: RandomState,
    stop_flag: AtomicBool,
}

/// Puts back the UAC setting that pre-login access replaced, but never turns on
/// what is off now (`current`). A setting that `apply` could not write stays in
/// the config, so that a retry restores it.
fn restore_uac_before_pre_login(
    cfg: &mut HostConfig,
    current: bool,
    apply: impl FnOnce(bool) -> bool,
) -> bool {
    let Some(previous) = cfg.pre_login_prev_uac else {
        return true;
    };
    let allow = previous && current;
    cfg.options.allow_uac_control = allow;
    let restored = apply(allow);
    if restored {
        cfg.pre_login_prev_uac = None;
    }
    restored
}

/// A UAC choice made during pre-login access outlives it. Saving other options
/// with UAC control still on (`before`) is no choice: pre-login access set that.
fn note_uac_choice(next: &mut HostConfig, before: bool) {
    let allow = next.options.allow_uac_control;
    if next.pre_login_prev_uac.is_some() && (!allow || !before) {
        next.pre_login_prev_uac = Some(allow);
    }
}

fn receive_notices(
    items: Vec<crate::worker_ipc::WorkerReceive>,
    recipient: Option<&crate::caller::Caller>,
) -> Vec<tailnet_desk_protocol::ServiceReceiveNotice> {
    let Some(user) = recipient.filter(|c| c.session != 0 && c.session != u32::MAX) else {
        return Vec::new();
    };
    items
        .into_iter()
        .filter(|item| item.windows_session == user.session && item.user_sid == user.sid)
        .map(|item| tailnet_desk_protocol::ServiceReceiveNotice {
            id: item.id,
            saved_name: item.saved_name,
            size_bytes: item.size_bytes,
            expires_at_tick: item.expires_at_tick,
        })
        .collect()
}

impl HostManager {
    pub fn new(store: HostStore) -> Self {
        let (config, recovery) = store.startup_config();
        Self {
            store,
            config_unread: AtomicBool::new(config.is_none()),
            uac_checked: AtomicBool::new(false),
            keep_off: AtomicBool::new(false),
            config: Mutex::new(config.unwrap_or_default()),
            confirm_enabled: AtomicBool::new(recovery.enable_host),
            replace_pin: AtomicBool::new(recovery.reset_pin),
            worker: Mutex::new(None),
            worker_stopping: AtomicBool::new(false),
            lifecycle: Mutex::default(),
            retry_console: AtomicU32::new(0),
            lifecycle_waiting: AtomicUsize::new(0),
            turning_off: AtomicUsize::new(0),
            cut_starts: AtomicUsize::new(0),
            start_failed: AtomicBool::new(false),
            transition: Mutex::default(),
            pending_disarm: Mutex::default(),
            spent_timers: AtomicU64::new(0),
            resets: AtomicU64::new(0),
            wake_lock: Mutex::new(0),
            wake_cv: Condvar::new(),
            console_logoffs: Mutex::default(),
            logoff_ready: Condvar::new(),
            pending_listener_wake: AtomicBool::new(false),
            tailscale_unattended: Arc::default(),
            settings_access: SettingsAccessManager::new(),
            unlock_or_resume: Mutex::new(()),
            #[cfg(test)]
            unlock_waiting_turn: AtomicU64::new(0),
            state_key: RandomState::new(),
            stop_flag: AtomicBool::new(false),
        }
    }

    pub fn system_default() -> Result<Self, ServiceError> {
        Ok(Self::new(HostStore::system_default()?))
    }

    pub fn store(&self) -> &HostStore {
        &self.store
    }

    fn config(&self) -> MutexGuard<'_, HostConfig> {
        let mut cfg = self.config.lock().unwrap_or_else(|e| e.into_inner());
        let keep_off = self.keep_off.load(Ordering::Acquire);
        let recovering = self.config_unread.load(Ordering::Acquire);
        if recovering {
            let mut recovery = HostRecovery::default();
            let Ok(saved) = self.store.try_startup_config(&mut recovery) else {
                return cfg;
            };
            *cfg = saved;
            if keep_off {
                cfg.enabled = false;
            }
            self.confirm_enabled
                .store(recovery.enable_host && !keep_off, Ordering::Release);
            self.config_unread.store(false, Ordering::Release);
        }
        if keep_off {
            // A later activation supersedes this write. Never race its save before it
            // reaches the cache, or wait for lifecycle while holding config.
            if !cfg.enabled {
                let _guard = match self.lifecycle.try_lock() {
                    Ok(guard) => guard,
                    Err(std::sync::TryLockError::WouldBlock) => return cfg,
                    Err(std::sync::TryLockError::Poisoned(err)) => err.into_inner(),
                };
                if let Err(err) = self.store_recovered_off() {
                    if recovering {
                        tracing::warn!(%err, "could not store that hosting is off");
                    }
                    return cfg;
                }
            }
            self.keep_off.store(false, Ordering::Release);
        }
        cfg
    }

    // The device reset mark can hide a stored "on". Retry only that bit, not
    // an older copy of the owner's options.
    fn store_recovered_off(&self) -> Result<(), ServiceError> {
        let Some((owner, mut stored)) = self.store.scoped_config()? else {
            return self.store.turn_off_unowned();
        };
        if stored.enabled {
            stored.enabled = false;
            self.store.save_config_in_scope(owner, &stored)?;
        }
        Ok(())
    }

    /// Whether `cfg` holds the saved settings. Nothing based on it may be saved
    /// before that.
    fn config_is_read(&self, _cfg: &MutexGuard<'_, HostConfig>) -> bool {
        !self.config_unread.load(Ordering::Acquire)
    }

    pub(crate) fn invalidate_local_settings_leases(&self) {
        self.settings_access.invalidate_local_leases();
    }

    fn caller_scope_or_default(&self) -> SettingsScope {
        self.store.write_scope().unwrap_or(SettingsScope::LocalUser)
    }

    /// True once no worker is left, not even one that is still shutting down:
    /// until then its remote session may be live.
    fn worker_gone(&self) -> bool {
        let worker = self.worker.lock().unwrap_or_else(|e| e.into_inner());
        worker.is_none() && !self.worker_stopping.load(Ordering::Acquire)
    }

    /// The remote session and pending approvals of the hosting worker.
    ///
    /// Without a worker nobody can be connected. A worker that is there but
    /// does not answer may be serving a remote session, so that is an error and
    /// never "no session": callers must not treat such a request as local.
    fn active_session_and_pending(
        &self,
    ) -> Result<(Option<ActiveSessionInfo>, usize), AccessDenial> {
        if self.worker_gone() {
            return Ok((None, 0));
        }
        match self.worker_exchange(&WorkerCommand::GetSnapshot, Duration::from_secs(3)) {
            Some(WorkerReply::Snapshot(snapshot)) => {
                let snapshot = *snapshot;
                Ok((
                    snapshot.active_session.map(|session| ActiveSessionInfo {
                        session,
                        network: snapshot.active_network,
                        dns_suffix: snapshot.active_dns_suffix,
                    }),
                    snapshot.pending_approvals.len(),
                ))
            }
            // The exchange drops a worker that died, and its session with it.
            _ if self.worker_gone() => Ok((None, 0)),
            _ => Err(UNAVAILABLE_DENIAL),
        }
    }

    fn settings_snapshot(&self, scope: SettingsScope) -> SettingsAccessSnapshot {
        match self.active_session_and_pending() {
            Ok((active, _)) => {
                self.settings_access
                    .access_snapshot(&self.store, scope, active.as_ref())
            }
            Err(_) => SettingsAccessManager::unavailable_snapshot(&self.store),
        }
    }

    pub(crate) fn authorize_settings_request(
        &self,
        req: &Request,
    ) -> Result<SettingsGrant, AccessDenial> {
        // Capture invalidation generations and console session BEFORE any wait
        // (`active_session_and_pending()`, `unlock_or_resume`, `unlock_serial`,
        // or PBKDF2) so a concurrent `LockSettings` or console switch cannot be
        // undone by a queued unlock.
        let baseline = self.settings_access.capture_unlock_baseline();
        let scope = self.caller_scope_or_default();
        if SettingsAccessManager::always_allowed(req) {
            return self
                .settings_access
                .authorize(&self.store, scope, None, req, None)
                .map(|grant| grant.with_baseline(baseline));
        }
        let (active, _) = self.active_session_and_pending()?;
        // Before the gate: what it says is about another moment than the page showed.
        if let Request::UnlockSettings {
            pause: Some(shown), ..
        } = req
        {
            if !active.as_ref().is_some_and(|a| a.is_in(*shown)) {
                return Err(AccessDenial {
                    message: STATE_CHANGED_MSG,
                    rate_limited: false,
                });
            }
        }
        let mut current_options = {
            let cfg = self.config();
            // Next to the defaults, a request could pass as "no change" or hide what it
            // weakens, and be saved over the real settings a moment later.
            if !self.config_is_read(&cfg)
                && matches!(
                    req,
                    Request::SetHostOptions { .. } | Request::SetHostEnabled { enabled: true, .. }
                )
            {
                return Err(UNAVAILABLE_DENIAL);
            }
            cfg.options.clone()
        };
        // The policy in force, which "no change" would otherwise overwrite.
        current_options.allow_uac_control = self.allow_uac_control();
        match self.settings_access.authorize(
            &self.store,
            scope,
            active.as_ref(),
            req,
            Some(&current_options),
        ) {
            Ok(grant) => Ok(grant.with_baseline(baseline)),
            Err(denial) => {
                if let Some(a) = active.as_ref().filter(|a| a.is_connected()) {
                    self.store.audit(
                        Alert,
                        "settingsBlockedRemote",
                        (!matches!(req, Request::SetPeerTagPolicy { .. })).then_some((
                            &a.session.peer_id,
                            &a.session.peer_name,
                            &a.session.peer_ip,
                        )),
                        "",
                    );
                }
                Err(denial)
            }
        }
    }

    pub(crate) fn denial_response(denial: AccessDenial) -> Response {
        Response::Error {
            code: if denial.rate_limited {
                ErrorCode::RateLimited
            } else {
                ErrorCode::Unauthorized
            },
            message: denial.message.into(),
        }
    }

    pub(crate) fn get_settings_access(&self) -> Response {
        let access = self.settings_snapshot(self.caller_scope_or_default());
        Response::SettingsAccessResponse { access }
    }

    pub(crate) fn get_settings_protection(
        &self,
        _grant: &SettingsGrant,
    ) -> Result<Response, ServiceError> {
        let policy = self.store.settings_enforcement()?.policy;
        let access = self.settings_snapshot(self.caller_scope_or_default());
        Ok(Response::SettingsProtectionResponse { policy, access })
    }

    pub(crate) fn set_settings_protection(
        &self,
        expected_revision: u64,
        remote: RemoteSettingsAccess,
        local: LocalSettingsAuth,
        _grant: &SettingsGrant,
    ) -> Result<Response, ServiceError> {
        let _guard = self.lifecycle();
        let scope = self.store.write_scope()?;
        let current = self.store.settings_enforcement()?.policy;
        crate::caller::changes_access(AccessChange::new(
            remote.is_weakening(current.remote) || current.local.is_strengthening(local),
            current.remote.is_weakening(remote) || current.local.is_weakening(local),
        ));
        // Invariant I7: enabling or strengthening LocalSettingsAuth requires Admin
        // AND a fresh (<5m) verified PIN/OTP proof on the active console session.
        if current.local.is_strengthening(local) {
            if self.store.is_system_store() && scope != SettingsScope::Admin {
                return Err(ServiceError::AccessDenied(
                    "administrator required for host configuration".into(),
                ));
            }
            if !self
                .settings_access
                .has_recent_console_proof(&self.store, local.required_factors())
            {
                return Err(ServiceError::AccessDenied(
                    "live credential proof required before enabling local settings auth".into(),
                ));
            }
        }
        let has_pin = self.store.has_pin_checked()?;
        let (policy, changed) =
            self.store
                .save_settings_protection(expected_revision, remote, local, has_pin)?;
        if changed {
            self.settings_access.invalidate_all_leases();
            self.store
                .audit(Access, "settingsProtectionChanged", None, "");
            let options = self.config().options.clone();
            let sync = self.sync_security(
                WorkerCommand::update_options(options),
                "settings protection updated",
            );
            if matches!(sync, Response::Error { .. }) {
                return Ok(sync);
            }
        }
        let access = self.settings_snapshot(scope);
        Ok(Response::SettingsProtectionResponse { policy, access })
    }

    pub(crate) fn unlock_settings(
        &self,
        grant: &SettingsGrant,
        pin: Option<&str>,
        otp: Option<&str>,
    ) -> Response {
        #[cfg(test)]
        self.unlock_waiting_turn.fetch_add(1, Ordering::AcqRel);
        let _turn = (self.unlock_or_resume.lock()).unwrap_or_else(|e| e.into_inner());
        let scope = self.caller_scope_or_default();
        let active = match self.active_session_and_pending() {
            Ok((active, _)) => active,
            Err(denial) => return Self::denial_response(denial),
        };
        // What the user at this PC asked for in a pause must not go to the viewer after it.
        if !grant.still_fits(active.as_ref()) {
            return Self::state_changed();
        }
        let peer_meta = active
            .as_ref()
            .filter(|a| a.is_connected() && !a.session.privacy_paused)
            .map(|a| {
                (
                    a.session.peer_id.as_str(),
                    a.session.peer_name.as_str(),
                    a.session.peer_ip.as_str(),
                )
            });
        match self.settings_access.unlock_with(
            &self.store,
            scope,
            active.as_ref(),
            pin,
            otp,
            Some(grant.baseline()),
            || {
                let (latest, _) = self.active_session_and_pending()?;
                Ok(grant.still_fits(latest.as_ref()))
            },
        ) {
            Ok(access) => {
                self.store.audit(
                    Access,
                    "settingsUnlockOk",
                    peer_meta,
                    if peer_meta.is_some() {
                        "remote"
                    } else {
                        "local"
                    },
                );
                Response::SettingsAccessResponse { access }
            }
            Err(denial) if denial.message == STATE_CHANGED_MSG => Self::state_changed(),
            Err(denial) => {
                self.store.audit(
                    Alert,
                    "settingsUnlockDenied",
                    peer_meta,
                    if peer_meta.is_some() {
                        "remote"
                    } else {
                        "local"
                    },
                );
                Self::denial_response(denial)
            }
        }
    }

    pub(crate) fn lock_settings(&self) -> Response {
        // Invalidate leases and bump invalidation generations immediately before
        // any worker IPC so an in-flight `unlock_settings` PBKDF2 cannot commit.
        self.settings_access.invalidate_all_leases();
        let scope = self.caller_scope_or_default();
        let access = match self.active_session_and_pending() {
            Ok((active, _)) => self
                .settings_access
                .lock(&self.store, scope, active.as_ref()),
            // Locking must work even when the session is unknown.
            Err(_) => {
                self.settings_access.invalidate_all_leases();
                SettingsAccessManager::unavailable_snapshot(&self.store)
            }
        };
        Response::SettingsAccessResponse { access }
    }

    pub(crate) fn recover_settings_protection(
        &self,
        clear_credentials: bool,
    ) -> Result<Response, ServiceError> {
        let mut transition = self.transition.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = self.lifecycle();
        // Decided here, and not by whoever asks for the recovery.
        let for_damage =
            self.settings_access.damage_offered_recovery() || self.pin_now() == PinNow::Damaged;
        let (active, pending_count) = self
            .active_session_and_pending()
            .map_err(|denial| ServiceError::AccessDenied(denial.message.into()))?;
        SettingsAccessManager::require_admin_recovery_conditions(
            &self.store,
            active.as_ref(),
            pending_count,
        )?;
        let caller = self.caller_scope_or_default();
        // Whoever asked for it can have been told by now that it failed. Once it has begun,
        // all of it is done.
        crate::caller::still_asked()?;
        crate::caller::begun();
        // Later steps run even if an earlier one failed, so as little access as
        // possible is left behind; any failure is then reported and audited.
        // The one exception is the policy, which stays while hosting may come
        // back by itself.
        let mut failed: Vec<&'static str> = Vec::new();
        let mut pin_works = false;
        // The PC stays with its owner, and nobody becomes it here.
        let fallback = (!self.store.is_system_store()).then_some(caller);
        let mut hosting_off = matches!(
            self.disable_locked(&mut transition, fallback, false),
            Response::Ack { ok: true, .. }
        );
        if !hosting_off {
            failed.push("hosting");
        }
        let uac_now = self.allow_uac_control();
        // The account that lost the PC to the administrator only for access before sign-in.
        let mut give_back = None;
        {
            // What is in memory can be older, or nothing but the defaults.
            let stored = self.store.scoped_config();
            // Such settings are whole, and the owner agreed only to lose the credentials.
            let keep = stored.as_ref().is_err_and(ServiceError::is_not_now);
            let mut cfg = self.config();
            let (owner, mut next) = match stored {
                Ok(Some((owner, stored))) => (Some(owner), stored),
                Ok(None) => (fallback, HostConfig::default()),
                // Whose they were cannot be told any more.
                Err(_) => (
                    Some(caller),
                    HostConfig {
                        // Settings that are whole still have it, and the next try saves this.
                        pre_login_origin: cfg.pre_login_origin.filter(|_| keep),
                        ..cfg.clone()
                    },
                ),
            };
            next.enabled = false;
            next.pre_login_access_enabled = false;
            // It stays until all the rest is done, so that a retry still finds it.
            if let (Some(SettingsScope::Admin), Some(PreLoginOrigin::Console(id))) =
                (owner, next.pre_login_origin)
            {
                give_back = Some(SettingsScope::Console(id));
            } else {
                next.pre_login_origin = None;
            }
            let uac_before = next.pre_login_prev_uac;
            let restored = restore_uac_before_pre_login(&mut next, uac_now, |allow| {
                !self.store.writes_uac_policy() || store::set_uac_control_policy(allow).is_ok()
            });
            if !restored {
                failed.push("uacPolicy");
            }
            let save = |owner| self.store.save_config_in_scope(owner, &next).is_ok();
            if !keep && owner.is_none_or(save) {
                // This save also makes up for an "off" that could not be stored above.
                hosting_off = true;
                // It replaced the settings that could not be read.
                self.config_unread.store(false, Ordering::Release);
                self.keep_off.store(false, Ordering::Release);
                failed.retain(|step| *step != "hosting");
            } else {
                failed.push("hostConfig");
                // The stored config still holds it, so a retry must see it too.
                next.pre_login_prev_uac = uac_before;
            }
            *cfg = next;
        }
        // Not before: until "off" is stored, only the mark of an unfinished device reset keeps
        // hosting off after a restart, and it stays until then.
        if hosting_off {
            match self.store.invalidate_device_grants() {
                Ok(_) => transition.pending_reset = false,
                Err(_) => failed.push("devices"),
            }
        }
        // If "off" was never stored, hosting can come back: keep it protected.
        let policy = if hosting_off {
            self.store
                .recover_settings_protection(clear_credentials)
                .ok()
        } else {
            None
        };
        if policy.is_none() {
            failed.push("policy");
        } else {
            // The PIN goes only after the policy that may require it.
            match self.recover_pin(clear_credentials, for_damage) {
                Some(works) => pin_works = works,
                None => failed.push("pin"),
            }
        }
        // Pre-login access is off, so its key goes back to the account it came from.
        // If "off" was not stored, a restart still needs the key at the sign-in screen.
        if hosting_off && self.store.demote_totp_owner().is_err() {
            failed.push("authenticator");
        }
        if let Some(account) = give_back.filter(|_| failed.is_empty()) {
            if let Err(step) = self.give_host_back(account) {
                failed.push(step);
            }
        }
        self.settings_access.bump_pin_generation();
        // Whoever asked for hosting before this has to ask again.
        self.resets.fetch_add(1, Ordering::AcqRel);
        let mode = if clear_credentials {
            "clearCredentials"
        } else {
            "policyOnly"
        };
        let policy = match policy {
            Some(policy) if failed.is_empty() => policy,
            _ => {
                self.store
                    .audit(Alert, "settingsProtectionRecoveryFailed", None, mode);
                return Err(ServiceError::Win32(format!(
                    "settings recovery incomplete: {}",
                    failed.join(",")
                )));
            }
        };
        self.store
            .audit(Alert, "settingsProtectionRecovered", None, mode);
        if pin_works {
            // Said once. Whoever still wants to get rid of that PIN asks again.
            self.settings_access.forget_recovery_offer();
            return Err(ServiceError::Win32(RECOVERY_PIN_WORKS_MSG.into()));
        }
        let scope = self.caller_scope_or_default();
        let access = self
            .settings_access
            .access_snapshot(&self.store, scope, None);
        Ok(Response::SettingsProtectionResponse { policy, access })
    }

    /// The last step of a reset. The PIN goes first: with it alone the account cannot start
    /// anything, and the settings still tell the next try whose they are.
    fn give_host_back(&self, account: SettingsScope) -> Result<(), &'static str> {
        // Otherwise there is none, or an earlier try has given it back.
        if let Some((SettingsScope::Admin, pin)) = self.store.scoped_pin().map_err(|_| "pin")? {
            let saved = self.store.save_pin_in_scope(account, &pin);
            saved.map_err(|_| "pin")?;
        }
        let mut cfg = self.config();
        let next = HostConfig {
            pre_login_origin: None,
            ..cfg.clone()
        };
        let saved = self.store.save_config_in_scope(account, &next);
        saved.map_err(|_| "hostConfig")?;
        *cfg = next;
        Ok(())
    }

    /// The uninstaller of 1.3.7 and 1.3.8 deleted the registry value of UAC control, and a
    /// missing value means on. The choice is still in the stored settings, so an "off" there is
    /// written again. This never turns anything on. `false`: not done yet, so nobody may get in.
    pub fn keep_uac_control_off(&self) -> bool {
        if !self.store.is_system_store() || self.uac_checked.load(Ordering::Acquire) {
            return true;
        }
        let cfg = self.config();
        if !self.config_is_read(&cfg) {
            return false;
        }
        // Access before sign-in turns this option on. What was chosen before it is kept apart, and
        // comes back when that access is turned off.
        if !cfg.options.allow_uac_control {
            match store::uac_control_is_missing() {
                Ok(false) => {}
                Ok(true) => {
                    if let Err(err) = store::set_uac_control_policy(false) {
                        tracing::warn!(%err, "could not write that UAC control is off");
                        return false;
                    }
                }
                Err(()) => return false,
            }
        }
        self.uac_checked.store(true, Ordering::Release);
        true
    }

    pub fn allow_uac_control(&self) -> bool {
        self.uac_in_force(&self.config())
    }

    /// The policy counts. The copy of it in the settings counts only while there is none.
    fn uac_in_force(&self, cfg: &HostConfig) -> bool {
        if self.store.is_system_store() {
            let read = !self.config_unread.load(Ordering::Acquire);
            store::uac_control_in_force(read && cfg.options.allow_uac_control)
        } else {
            cfg.options.allow_uac_control
        }
    }

    /// The options that hosting has, or would start with now, and the number that stands for
    /// this state. Both the snapshot and the start of hosting take them from here, so that
    /// nothing starts that was not on show. `cfg` is the locked configuration, and `at` tells
    /// for whom and when. An unknown owner has a state of its own.
    fn state(&self, cfg: &HostConfig, at: &StateAt) -> (ServiceHostOptions, u64) {
        let StateAt { owner, active, now } = *at;
        let uac = self.uac_in_force(cfg);
        let mut options = options_to_start(cfg, owner.flatten(), active, now);
        options.allow_uac_control = uac;
        let passed = cfg.options.host_disarm_at_unix.is_some_and(|at| at <= now);
        let rolled_back = cfg.enabled
            && options.host_disarm_at_unix.is_some_and(|at| {
                at > now && *self.pending_disarm() == Some((at, DisarmPhase::WaitingForSession))
            });
        if rolled_back {
            // Clients recognize a pending stop by an elapsed timestamp. Use
            // a stable one so the displayed options do not change every second.
            options.host_disarm_at_unix = Some(0);
        }
        let spent = self.spent_timers.load(Ordering::Acquire);
        // A reset takes back whatever was asked for before it, also if it shows nothing else.
        let resets = self.resets();
        let parts = (cfg, owner, active, uac, passed, rolled_back, spent, resets);
        let state = match serde_json::to_vec(&parts) {
            Ok(parts) => self.state_key.hash_one(parts),
            // Nobody has seen this one.
            Err(_) => RandomState::new().hash_one(now),
        };
        (options, state)
    }

    fn state_now(&self) -> StateAt {
        let stored = self.store.scoped_config();
        StateAt::now(stored.ok().map(|stored| stored.map(|(scope, _)| scope)))
    }

    /// The options with which hosting starts, if they still are what the user saw: `shown`.
    /// Whoever starts it has to use these. A second look could find others.
    fn options_as_shown(
        &self,
        cfg: &HostConfig,
        at: &StateAt,
        shown: Option<u64>,
    ) -> Result<ServiceHostOptions, Box<Response>> {
        // They may belong to another account.
        if at.owner.is_none() {
            return Err(Box::new(Self::config_error(&self.store)));
        }
        let (options, state) = self.state(cfg, at);
        if shown.is_some_and(|shown| shown != state) {
            return Err(Box::new(Self::state_changed()));
        }
        Ok(options)
    }

    fn state_changed() -> Response {
        Response::Error {
            code: ErrorCode::Internal,
            message: STATE_CHANGED_MSG.into(),
        }
    }

    pub fn wake(&self) {
        if let Ok(mut seq) = self.wake_lock.lock() {
            *seq = seq.wrapping_add(1);
            self.wake_cv.notify_all();
        }
    }

    fn logoffs(&self) -> MutexGuard<'_, ConsoleLogoffs> {
        self.console_logoffs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Only the SCM handler has the original WTS session ID. A synthetic
    /// `notify_session_change` cannot issue a logoff or bridge a missing event.
    pub fn observe_scm_console(event: u32, session: u32, arrived: Instant) {
        let Some(manager) = global_manager() else {
            return;
        };
        let epoch = crate::helper::EPOCH.load(Ordering::Acquire);
        manager.record_console_event(event, session, arrived, epoch);
    }

    fn record_console_event(&self, event: u32, session: u32, arrived: Instant, epoch: u64) {
        // Re-login can reuse an ID. Unlike the helper epoch, only a verified
        // handover of this console may cancel its crash-loop deadline.
        let changed = matches!(
            event,
            WTS_SESSION_LOGON | WTS_SESSION_LOGOFF | WTS_CONSOLE_CONNECT | WTS_CONSOLE_DISCONNECT
        ) && self
            .retry_console
            .compare_exchange(session, 0, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok();
        let queued = self.logoffs().observe(event, session, arrived, epoch);
        if queued {
            self.logoff_ready.notify_one();
        }
        if queued || changed {
            self.wake();
        }
    }

    fn observe_worker_console(&self, session: u32, backoff: &mut WorkerBackoff) {
        if self.retry_console.load(Ordering::Acquire) != session {
            self.retry_console.store(session, Ordering::Release);
            *backoff = WorkerBackoff::default();
        }
    }

    pub fn cancel_scm_logoff() {
        if let Some(manager) = global_manager() {
            manager.logoffs().cancel();
        }
    }

    fn advance_generation(&self, transition: &mut HostTransition) {
        self.logoffs().cancel();
        transition.generation = transition.generation.wrapping_add(1);
    }

    /// Signals the supervisor to wake immediately AND forward a non-blocking
    /// listener retry wake to any running worker (e.g. after boot/resume/session change).
    /// Safe to call from SCM control callbacks.
    pub fn request_listener_wake(&self) {
        self.pending_listener_wake.store(true, Ordering::Release);
        self.wake();
    }

    fn invalidate_tailscale_unattended_cache(&self) {
        *self.tailscale_unattended.last() = None;
    }

    fn cached_tailscale_unattended(&self, force_refresh: bool) -> TailscaleUnattendedState {
        let now = Instant::now();
        if force_refresh {
            self.cached_tailscale_unattended_with(true, now, detect_tailscale_unattended)
        } else {
            self.last_tailscale_unattended(now, detect_tailscale_unattended)
        }
    }

    /// The last known state at once, or `Unavailable`. An old or missing one is renewed in
    /// the background, so that a slow Tailscale does not hold up the answer to an unrelated
    /// request.
    fn last_tailscale_unattended(
        &self,
        now: Instant,
        probe: impl FnOnce() -> TailscaleUnattendedState + Send + 'static,
    ) -> TailscaleUnattendedState {
        let cache = &self.tailscale_unattended;
        let last = *cache.last();
        if last.is_none_or(|(at, _)| {
            now.saturating_duration_since(at) >= TAILSCALE_UNATTENDED_CACHE_TTL
        }) && self.store.is_system_store()
            && !cache.refreshing.swap(true, Ordering::AcqRel)
        {
            let shared = cache.clone();
            let started = std::thread::Builder::new()
                .name("svc-tailscale-state".into())
                .spawn(move || {
                    shared.refresh(Duration::ZERO, probe);
                    shared.refreshing.store(false, Ordering::Release);
                });
            if started.is_err() {
                cache.refreshing.store(false, Ordering::Release);
            }
        }
        last.map_or(TailscaleUnattendedState::Unavailable, |(_, state)| state)
    }

    fn cached_tailscale_unattended_with(
        &self,
        force_refresh: bool,
        now: Instant,
        probe: impl FnOnce() -> TailscaleUnattendedState,
    ) -> TailscaleUnattendedState {
        let min_age = if force_refresh {
            TAILSCALE_UNATTENDED_REFRESH_COOLDOWN
        } else {
            TAILSCALE_UNATTENDED_CACHE_TTL
        };
        let last = *self.tailscale_unattended.last();
        if let Some((_, state)) =
            last.filter(|(at, _)| now.saturating_duration_since(*at) < min_age)
        {
            return state;
        }
        if !self.store.is_system_store() {
            return last.map_or(TailscaleUnattendedState::Unavailable, |(_, state)| state);
        }
        self.tailscale_unattended.refresh(min_age, probe)
    }

    fn pin_now(&self) -> PinNow {
        let read = self.settings_access.read_pin(&self.store);
        match read.pin {
            Some(None) => PinNow::Missing,
            Some(Some(_)) => PinNow::Good,
            None if read.damaged => PinNow::Damaged,
            None => PinNow::Unread,
        }
    }

    /// Removes the PIN if it is to be cleared, `for_damage` only if it is damaged. Returns
    /// whether it was kept because it works again, or nothing if this failed. The caller
    /// holds the lifecycle lock.
    fn recover_pin(&self, clear: bool, for_damage: bool) -> Option<bool> {
        let pin = self.pin_now();
        if !clear {
            // Otherwise the settings would be closed again at once, or may be.
            return matches!(pin, PinNow::Good | PinNow::Missing).then_some(false);
        }
        match pin {
            // It can be a good one.
            PinNow::Unread => return None,
            PinNow::Good if for_damage => return Some(true),
            PinNow::Good | PinNow::Damaged | PinNow::Missing => {}
        }
        self.store.clear_pin().ok()?;
        self.replace_pin.store(false, Ordering::Release);
        self.settings_access.pin_replaced();
        Some(false)
    }

    fn pre_login_snapshot_fields(
        &self,
        scoped_cfg: Option<(SettingsScope, HostConfig)>,
        claim_scope: HostSettingsScope,
        pin_scope: Option<SettingsScope>,
        allow_uac_control: bool,
        force_refresh_tailscale: bool,
    ) -> (bool, HostSettingsScope, TailscaleUnattendedState) {
        let settings_scope = match scoped_cfg {
            Some((SettingsScope::Admin, _)) => HostSettingsScope::Admin,
            // The store reports both a missing file and an Unbound upgrade
            // as None. Only the tag owner's confirmation requirement survives,
            // never the legacy host's permissions or pre-login state.
            None => claim_scope,
            _ => HostSettingsScope::User,
        };
        let pre_login_access_enabled = if self.store.is_system_store() {
            matches!(
                scoped_cfg,
                Some((SettingsScope::Admin, ref cfg))
                    if cfg.enabled && cfg.pre_login_access_enabled
            ) && pin_scope == Some(SettingsScope::Admin)
                && allow_uac_control
        } else {
            matches!(
                scoped_cfg,
                Some((SettingsScope::LocalUser, ref cfg))
                    if cfg.enabled && cfg.pre_login_access_enabled
            ) && pin_scope == Some(SettingsScope::LocalUser)
                && allow_uac_control
        };
        let tailscale_unattended = self.cached_tailscale_unattended(force_refresh_tailscale);
        (
            pre_login_access_enabled,
            settings_scope,
            tailscale_unattended,
        )
    }

    pub(super) fn has_live_worker(&self) -> bool {
        // Never block the SCM callback on an in-flight pipe exchange.
        self.worker
            .try_lock()
            .is_ok_and(|g| g.as_ref().is_some_and(RunningWorker::is_alive))
    }

    fn config_error(store: &HostStore) -> Response {
        Response::Error {
            code: ErrorCode::Internal,
            message: store.config_unread().to_string(),
        }
    }

    fn is_enabled(&self) -> bool {
        self.config().enabled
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
        // Nothing is stored for a resume, so this is where a late one ends.
        let resumes = matches!(cmd, WorkerCommand::SetPrivacyPaused { paused: false, .. });
        if resumes {
            if crate::caller::still_asked().is_err() {
                return None;
            }
            // Whatever was unlocked before or in the pause must not be there for the viewer.
            self.settings_access.invalidate_all_leases();
        }
        let result = exchange_worker(&worker.pipe, &self.stop_flag, &mut worker.seq, cmd, timeout);
        match result {
            Ok(reply) => {
                worker.consecutive_failures = 0;
                if let WorkerReply::Snapshot(snapshot) = &reply {
                    worker.seen_session = snapshot
                        .active_session
                        .as_ref()
                        .map(|s| s.session_id.clone());
                }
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
        let retry_hevc = matches!(
            command,
            WorkerCommand::UpdateOptions {
                retry_hevc: true,
                ..
            }
        );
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
                if let Some(RunningWorker { _job, process, .. }) = failed {
                    drop(_job);
                    if retry_hevc {
                        // The old failures must not outlive this worker, which
                        // owns the marker until it has ended.
                        // SAFETY: process is owned for the duration of the wait.
                        unsafe {
                            let _ = WaitForSingleObject(raw_handle(&process), 1_000);
                        }
                        super::host_worker::reset_stored_hevc(&self.store);
                    }
                }
                self.wake();
                return Response::Error {
                    code: ErrorCode::Internal,
                    message:
                        "Settings saved but worker update unconfirmed. Worker stopped for reload."
                            .into(),
                };
            }
        }
        // The worker is the sole writer of its GPU marker while alive. With
        // no worker, lifecycle excludes a concurrent launch during this reset.
        if guard.is_none() && retry_hevc {
            super::host_worker::reset_stored_hevc(&self.store);
        }
        Response::Ack {
            ok: true,
            detail: detail.into(),
        }
    }

    fn stop_worker(&self, cause: crate::HostStop) {
        struct Stopping<'a>(&'a AtomicBool);
        impl Drop for Stopping<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }

        let taken = {
            let mut slot = self.worker.lock().unwrap_or_else(|e| e.into_inner());
            slot.take().map(|worker| {
                self.worker_stopping.store(true, Ordering::Release);
                // Dropped last: the job object kills the worker before that.
                (Stopping(&self.worker_stopping), worker)
            })
        };
        if let Some((_stopping, mut worker)) = taken {
            let answer = exchange_worker(
                &worker.pipe,
                &AtomicBool::new(false),
                &mut worker.seq,
                &WorkerCommand::Shutdown { cause },
                Duration::from_secs(1),
            );
            let console_lost = answer.is_err()
                && worker.is_alive()
                && worker.session_id != query_active_console_session_id();
            let limit = worker_exit_wait(answer.as_ref().ok(), console_lost);
            // SAFETY: The process handle stays alive until the wait or its deadline.
            unsafe {
                let _ = WaitForSingleObject(raw_handle(&worker.process), limit.as_millis() as u32);
            }
        }
    }

    fn lifecycle(&self) -> MutexGuard<'_, WorkerBackoff> {
        let _waiting = Counted::new(&self.lifecycle_waiting);
        let guard = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        crate::caller::turn_came();
        guard
    }

    /// Starts a worker, which holds `lifecycle` meanwhile. It gives way at once to "off"
    /// and to the end of the service, and after a while to other requests that wait. The
    /// supervisor starts it again with the new settings.
    fn start_worker<T>(
        &self,
        started: Instant,
        stop: &AtomicBool,
        launch: impl FnOnce(&dyn Fn() -> bool) -> Result<T, ServiceError>,
    ) -> Result<T, ServiceError> {
        let may_be_cut = self.cut_starts.load(Ordering::Acquire) < MAX_CUT_STARTS;
        let cut = Cell::new(false);
        let cancelled = || {
            if stop.load(Ordering::Acquire) || self.turning_off.load(Ordering::Acquire) > 0 {
                return true;
            }
            if may_be_cut
                && started.elapsed() >= START_GRACE
                && self.lifecycle_waiting.load(Ordering::Acquire) > 0
            {
                cut.set(true);
            }
            cut.get()
        };
        // A new worker looks at the network by itself. It may read its first command only
        // after some seconds, and late answers count against it. But it may have looked
        // already when a wake arrives during the launch, so that one is still sent.
        let waiting = self.pending_listener_wake.swap(false, Ordering::AcqRel);
        let launched = if self.keep_uac_control_off() {
            launch(&cancelled)
        } else {
            Err(ServiceError::Win32("UAC control is not known yet".into()))
        };
        if launched.is_err() && waiting {
            self.pending_listener_wake.store(true, Ordering::Release);
        }
        // One that gave way to something else has not failed.
        let gave_way = launched.is_err() && cancelled();
        if !gave_way {
            self.start_failed
                .store(launched.is_err(), Ordering::Release);
            self.cut_starts.store(0, Ordering::Release);
        } else if cut.get() {
            self.cut_starts.fetch_add(1, Ordering::AcqRel);
        }
        launched
    }

    fn ensure_worker_running(&self, stop: &AtomicBool) -> WorkerCheck {
        // Retrying an outstanding "off" in config() needs lifecycle to be free.
        if self.keep_off.load(Ordering::Acquire) {
            drop(self.config());
        }
        let mut backoff = self.lifecycle();
        if !self.is_enabled() {
            self.stop_worker(crate::HostStop::Disconnect);
            self.start_failed.store(false, Ordering::Release);
            *backoff = WorkerBackoff::default();
            return WorkerCheck::Wait(WORKER_POLL);
        }
        if !is_running_as_system() || current_session() != Some(0) {
            return WorkerCheck::Wait(WORKER_POLL);
        }
        if stop.load(Ordering::Acquire) {
            self.stop_worker(crate::HostStop::Restart);
            return WorkerCheck::Wait(WORKER_POLL);
        }
        let active_session = query_active_console_session_id();
        self.observe_worker_console(active_session, &mut backoff);
        let retire = {
            let mut guard = self.worker.lock().unwrap_or_else(|e| e.into_inner());
            if guard.as_mut().is_some_and(|w| {
                w.is_alive()
                    && keep_worker(
                        w.session_id,
                        active_session,
                        &mut w.console_missing_since,
                        Instant::now(),
                    )
            }) {
                return WorkerCheck::Running;
            }
            guard.is_some()
        };
        // Never defer removal of a worker that lost its console. Backoff
        // applies only to launching its replacement, outside the IPC lock.
        if retire {
            let cause = super::host_worker::session_watch_stop(super::is_system_shutting_down());
            self.stop_worker(cause);
        }
        let wait = backoff.before_launch(Instant::now());
        if !wait.is_zero() {
            self.start_failed.store(true, Ordering::Release);
            return WorkerCheck::Wait(wait.min(WORKER_POLL));
        }
        if !live_console(active_session) {
            self.start_failed.store(true, Ordering::Release);
            return WorkerCheck::Failed(
                ServiceError::AccessDenied("no active console session".into()),
                backoff.launch_failed(),
            );
        }
        match self.start_worker(Instant::now(), stop, |cancelled| {
            launch_host_worker(active_session, cancelled)
        }) {
            Ok(launched) => {
                backoff.connected(Instant::now());
                let mut guard = self.worker.lock().unwrap_or_else(|e| e.into_inner());
                *guard = Some(launched);
                WorkerCheck::Running
            }
            // A start interrupted by a waiting operation is not a failed launch.
            Err(_)
                if stop.load(Ordering::Acquire)
                    || self.turning_off.load(Ordering::Acquire) != 0
                    || self.cut_starts.load(Ordering::Acquire) != 0 =>
            {
                WorkerCheck::Wait(WORKER_POLL)
            }
            Err(err) => WorkerCheck::Failed(err, backoff.launch_failed()),
        }
    }

    fn forward_listener_wake(&self) {
        if self.pending_listener_wake.swap(false, Ordering::AcqRel)
            && self
                .worker_exchange(&WorkerCommand::WakeListener, Duration::from_secs(2))
                .is_none()
        {
            self.pending_listener_wake.store(true, Ordering::Release);
        }
    }

    fn confirm_logoff(&self, notice: ConsoleLogoff, stop: &AtomicBool) {
        let route = || {
            if stop.load(Ordering::Acquire)
                || self.stop_flag.load(Ordering::Acquire)
                || self.turning_off.load(Ordering::Acquire) > 0
                || !notice.fresh(Instant::now())
            {
                return None;
            }
            self.logoffs().route(notice)
        };
        if route().is_none() {
            return;
        }
        // The worker validates the original live-console receipt and its exact
        // session before calling us. Never substitute a successor's ID for it.
        let verified = Cell::new(ConsoleVacancy::default());
        let still_logged_off = || {
            let mut vacancy = verified.get();
            if vacancy.observed.is_none() {
                tracing::info!(target: STATE_CHANGE, code = "growthLogoffNotice");
            }
            while let Some(path) = route() {
                // notify_session_change increments EPOCH before the SCM handler
                // publishes the matching transition. Never sample in that gap.
                if path.0 == crate::helper::EPOCH.load(Ordering::Acquire) {
                    let active = query_active_console_session_id();
                    let check = vacancy.sample(notice.session, path, active, |id| {
                        live_console(id).then(|| crate::host_worker::console_signed_in(id))
                    });
                    if check == VacancyCheck::Abort {
                        break;
                    }
                    if query_active_console_session_id() != active {
                        vacancy.previous = None;
                    } else if check == VacancyCheck::Vacant
                        && route() == Some(path)
                        && path.0 == crate::helper::EPOCH.load(Ordering::Acquire)
                    {
                        if verified.replace(vacancy).observed != Some(active) {
                            tracing::info!(target: STATE_CHANGE, code = "growthConsoleVacant");
                        }
                        return true;
                    }
                }
                thread::sleep(Duration::from_millis(50));
            }
            tracing::info!(target: STATE_CHANGE, code = "growthConsoleTransitionAborted");
            false
        };
        crate::host_worker::confirm_logged_off_growth(
            &self.store,
            notice.session,
            &still_logged_off,
        );
    }

    /// Supervises `--host-worker` in Session 0 until `stop` becomes true.
    pub fn monitor(&self, stop: &AtomicBool) {
        if !is_running_as_system() || current_session() != Some(0) {
            return;
        }
        self.with_logoff_observer(
            stop,
            |notice| self.confirm_logoff(notice, stop),
            || self.supervise(stop),
        );
    }

    // A worker launch or drain can outlast the entire receipt window. Keep a
    // single, sleeping consumer independent of lifecycle and worker IPC.
    fn with_logoff_observer(
        &self,
        stop: &AtomicBool,
        mut probe: impl FnMut(ConsoleLogoff) + Send,
        supervise: impl FnOnce(),
    ) {
        // Drop inside the scope, before its join, even if supervision unwinds.
        struct Close<'a>(&'a HostManager);
        impl Drop for Close<'_> {
            fn drop(&mut self) {
                let mut logoffs = self.0.logoffs();
                logoffs.closed = true;
                logoffs.cancel();
                self.0.logoff_ready.notify_one();
            }
        }

        thread::scope(|scope| {
            let _close = Close(self);
            if thread::Builder::new()
                .name("svc-growth-logoff".into())
                .spawn_scoped(scope, move || {
                    while let Some(notice) = self.next_logoff(stop) {
                        if self.is_enabled() {
                            probe(notice);
                        }
                    }
                })
                .is_err()
            {
                tracing::warn!(target: STATE_CHANGE, code = "growthProbeUnavailable");
            }
            supervise();
        });
    }

    fn next_logoff(&self, stop: &AtomicBool) -> Option<ConsoleLogoff> {
        // Publication and closure use this same mutex. A notice arriving before
        // the first wait or during a probe remains in the one-slot mailbox.
        let mut logoffs = self
            .logoff_ready
            .wait_while(self.logoffs(), |state| {
                state.pending.is_none() && !state.closed && !stop.load(Ordering::Acquire)
            })
            .unwrap_or_else(|e| e.into_inner());
        if logoffs.closed || stop.load(Ordering::Acquire) {
            return None;
        }
        logoffs.pending.take()
    }

    fn supervise(&self, stop: &AtomicBool) {
        let mut last_failure = None;
        while !stop.load(Ordering::Acquire) {
            let before = *self.wake_lock.lock().unwrap_or_else(|e| e.into_inner());
            self.check_disarm(now_unix());
            // The settings may have been busy at the start.
            self.keep_uac_control_off();
            let wait_for = match self.ensure_worker_running(stop) {
                WorkerCheck::Running => {
                    last_failure = None;
                    self.forward_listener_wake();
                    WORKER_POLL
                }
                WorkerCheck::Wait(delay) => delay,
                WorkerCheck::Failed(err, delay) => {
                    let reason = Some(err.to_string());
                    if last_failure != reason {
                        tracing::warn!(target: STATE_CHANGE, %err, "host worker not running");
                        last_failure = reason;
                    }
                    delay
                }
            };
            let seq_guard = self.wake_lock.lock().unwrap_or_else(|e| e.into_inner());
            let _ = self.wake_cv.wait_timeout_while(seq_guard, wait_for, |seq| {
                *seq == before && !stop.load(Ordering::Acquire)
            });
        }
        self.stop_for_service_exit();
    }

    fn stop_for_service_exit(&self) {
        self.stop_flag.store(true, Ordering::Release);
        let _guard = self.lifecycle();
        self.stop_worker(if self.is_enabled() {
            crate::HostStop::Restart
        } else {
            crate::HostStop::Disconnect
        });
    }

    pub fn get_host_snapshot(&self) -> Response {
        self.get_host_snapshot_inner(false, None)
    }

    pub fn refresh_pre_login_status(&self) -> Response {
        // Admin/SYSTEM callers (e.g. elevated CLI immediately after enabling Tailscale
        // unattended) invalidate the cache so the new state is visible at once; non-admin
        // callers are bounded by the 2s single-flight cooldown (P2-7).
        if matches!(self.store.write_scope(), Ok(SettingsScope::Admin)) {
            self.invalidate_tailscale_unattended_cache();
        }
        self.get_host_snapshot_inner(true, None)
    }

    pub(super) fn get_host_snapshot_inner(
        &self,
        force_refresh_tailscale: bool,
        recipient: Option<&crate::caller::Caller>,
    ) -> Response {
        let (enabled, (options, state), scoped_cfg) = {
            let cfg = self.config();
            if !self.config_is_read(&cfg) {
                return Self::config_error(&self.store);
            }
            // Use the same owner for the options and the pre-login display.
            // A failed read is not a missing configuration, even with a warm cache.
            let Ok(stored) = self.store.scoped_config() else {
                return Self::config_error(&self.store);
            };
            let at = StateAt::now(Some(stored.as_ref().map(|(scope, _)| *scope)));
            (cfg.enabled, self.state(&cfg, &at), stored)
        };
        let allow_uac_control = options.allow_uac_control;
        let worker = enabled
            .then(|| self.worker_exchange(&WorkerCommand::GetSnapshot, Duration::from_secs(3)))
            .flatten();
        // Same rule as `active_session_and_pending`: a silent worker is not "no session".
        let session_known = matches!(worker, Some(WorkerReply::Snapshot(_))) || self.worker_gone();
        // The worker's cached PIN can predate a replacement or a console switch.
        let Ok(pin) = self.settings_access.read_snapshot_pin(&self.store) else {
            return pin_unread();
        };
        let (
            bind_ip,
            port,
            host_fingerprint_sha256,
            allow_hevc,
            active_session,
            active_network,
            active_dns_suffix,
            pending_approvals,
            recent_receives,
            not_receiving,
        ) = match worker {
            Some(WorkerReply::Snapshot(snapshot)) => {
                let WorkerSnapshot {
                    bind_ip,
                    port,
                    host_fingerprint_sha256,
                    allow_hevc,
                    active_session,
                    active_network,
                    active_dns_suffix,
                    pending_approvals,
                    recent_receives,
                    not_receiving,
                    ..
                } = *snapshot;
                (
                    bind_ip,
                    port,
                    host_fingerprint_sha256,
                    allow_hevc,
                    active_session,
                    active_network,
                    active_dns_suffix,
                    pending_approvals,
                    recent_receives,
                    not_receiving,
                )
            }
            _ => (
                None,
                DEFAULT_PORT,
                self.store.load_fingerprint(),
                options.allow_hevc,
                None,
                None,
                None,
                Vec::new(),
                Vec::new(),
                // Nothing is known about a worker that is there but does not answer.
                (enabled && session_known && self.start_failed.load(Ordering::Acquire))
                    .then_some(HostNotReceiving::Worker),
            ),
        };
        // Sample the active user and expiry after any blocking worker exchange.
        let now = now_unix();
        let (device_access, reauthorize_devices, claim_scope) =
            match self.store.device_access_with_notice(now) {
                Ok((list, notice, scope)) => (Some(Box::new(list)), notice, scope),
                Err(_) => {
                    // A missing console account or unavailable grant book need
                    // not prevent us reading the independent restriction.
                    let scope = if scoped_cfg.is_none() && self.store.is_system_store() {
                        self.store.host_claim_scope().unwrap_or_default()
                    } else {
                        HostSettingsScope::User
                    };
                    (None, false, scope)
                }
            };
        let recovery = HostRecovery {
            enable_host: !enabled && self.confirm_enabled.load(Ordering::Acquire),
            reset_pin: self.replace_pin.load(Ordering::Acquire),
            reauthorize_devices,
        };
        let (pre_login_stored, settings_scope, tailscale_unattended) = self
            .pre_login_snapshot_fields(
                scoped_cfg,
                claim_scope,
                pin.scope,
                allow_uac_control,
                force_refresh_tailscale,
            );
        // Hosting can be off although that could not be stored.
        let pre_login_access_enabled = enabled && pre_login_stored;
        // Read TOTP status, active one-time code count, and settings-protection
        // enforcement under one lock and one DPAPI decryption to prevent torn snapshots.
        let credentials = self.store.read_snapshot_credentials(now);
        if credentials.as_ref().is_err_and(ServiceError::is_not_now) {
            return Self::config_error(&self.store);
        }
        let (totp_status, one_time_code_count, enforcement) = match credentials {
            Ok(creds) => (
                Some(creds.totp_status),
                creds.active_one_time_code_count,
                Ok(creds.enforcement),
            ),
            Err(err) => (None, 0, Err(err)),
        };
        let active_info = active_session.as_ref().map(|session| ActiveSessionInfo {
            session: session.clone(),
            network: active_network,
            dns_suffix: active_dns_suffix,
        });
        // An unreadable policy can demand recovery without ever judging the PIN.
        let pin_checked = session_known && enforcement.is_ok();
        let settings_access = if session_known {
            self.settings_access.access_snapshot_with_enforcement(
                &self.store,
                self.caller_scope_or_default(),
                active_info.as_ref(),
                enforcement,
                Some(&pin),
            )
        } else {
            SettingsAccessManager::unavailable_snapshot_with_enforcement(&self.store, enforcement)
        };
        let pin_gate = pin_checked.then_some(settings_access.gate);
        let Some(unattended_pin_configured) = pin.configured(pin_gate) else {
            return pin_unread();
        };
        Response::HostSnapshot {
            enabled,
            bind_ip,
            port,
            unattended_pin_configured,
            host_fingerprint_sha256,
            allow_uac_control,
            allow_host_curtain: options.allow_host_curtain,
            allow_hevc,
            active_session,
            pending_approvals,
            recent_receives: receive_notices(recent_receives, recipient),
            device_access,
            recovery,
            pre_login_access_enabled,
            settings_scope,
            tailscale_unattended,
            auto_lock_on_disconnect: options.auto_lock_on_disconnect,
            host_disarm_at_unix: options.host_disarm_at_unix,
            allow_ghost_pointer: options.allow_ghost_pointer,
            totp_status,
            one_time_code_count,
            settings_access: Some(Box::new(settings_access)),
            options: Some(Box::new(options)),
            state: Some(state),
            checked_host_options: true,
            not_receiving,
        }
    }

    pub fn set_host_enabled(&self, enabled: bool) -> Response {
        self.set_host_enabled_with_options(enabled, None)
    }

    /// How often the settings protection was reset. A request that turns hosting on takes it
    /// along before it waits for anything.
    pub(crate) fn resets(&self) -> u64 {
        self.resets.load(Ordering::Acquire)
    }

    fn asked(&self, switch: Switch) -> Asked {
        // In this order, a timer that is used up in between had run out by `at`.
        let spent_timers = self.spent_timers.load(Ordering::Acquire);
        Asked {
            at: now_unix(),
            spent_timers,
            resets: switch.resets.unwrap_or_else(|| self.resets()),
            shown: switch.shown,
        }
    }

    fn spend_timer(&self, transition: &mut HostTransition, deadline: u64) {
        transition.spent_timer = deadline;
        self.spent_timers.fetch_add(1, Ordering::AcqRel);
    }

    /// Whether the timer ran out or the settings protection was reset while the request
    /// waited for its turn. The settings no longer show that then. Only a count tells what
    /// came after the request: the clock may have been set back.
    fn ended_since(&self, asked: Asked, transition: &HostTransition) -> bool {
        self.resets() != asked.resets
            || self.spent_timers.load(Ordering::Acquire) != asked.spent_timers
                && transition.spent_timer > asked.at
    }

    fn superseded() -> Response {
        Response::Ack {
            ok: false,
            detail: "host request superseded".into(),
        }
    }

    fn pending_disarm(&self) -> MutexGuard<'_, Option<(u64, DisarmPhase)>> {
        self.pending_disarm
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn check_disarm(&self, now: u64) {
        // Match activation's lock order. Re-read the deadline under lifecycle
        // so a cancellation or reschedule cannot race a stale supervisor tick.
        let mut transition = self.transition.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = self.lifecycle();
        let (enabled, deadline) = {
            let cfg = self.config();
            (cfg.enabled, cfg.options.host_disarm_at_unix)
        };
        let mut pending = *self.pending_disarm();
        // A new activation owes no write for the previous one, even if the
        // clock went back and it kept the same (now future) deadline.
        if pending.is_some_and(|(at, phase)| {
            Some(at) != deadline || enabled && phase != DisarmPhase::WaitingForSession
        }) {
            *self.pending_disarm() = None;
            if !enabled && matches!(pending, Some((_, DisarmPhase::StoringOff))) {
                // The edit that replaced the old deadline also saved "off".
                // Finish that stop without overwriting the new timer.
                self.confirm_enabled.store(false, Ordering::Release);
                self.record_disable(&mut transition, true, Some("hostDisarmed"));
            }
            pending = None;
        }
        let Some(deadline) = deadline else { return };
        if now < deadline && pending.is_none() {
            return;
        }
        let fallback = self.supervisor_scope();
        if !enabled {
            let phase = pending.map(|(_, phase)| phase);
            let stopped = phase == Some(DisarmPhase::StoringOff);
            let mut cfg = self.config();
            let mut next = cfg.clone();
            next.options.host_disarm_at_unix = None;
            let stored = self.save_config_for_owner(Some(fallback), &next).is_ok();
            if !stopped && phase != Some(DisarmPhase::ClearingTimer) {
                // Even if the write failed, the expiry ends a pending start.
                // Retrying the write must not end a later request as well.
                if deadline > transition.requested_at {
                    self.advance_generation(&mut transition);
                }
                self.spend_timer(&mut transition, deadline);
            }
            if stored {
                *cfg = next;
                *self.pending_disarm() = None;
                if stopped {
                    self.confirm_enabled.store(false, Ordering::Release);
                }
            } else if !stopped {
                *self.pending_disarm() = Some((deadline, DisarmPhase::ClearingTimer));
            }
            drop(cfg);
            // Only a timer that actually stopped hosting owes an audit entry
            // and the retirement of grants once "off" is durable.
            if stopped && (stored || !self.store.device_reset_pending().unwrap_or(false)) {
                self.record_disable(&mut transition, stored, stored.then_some("hostDisarmed"));
            }
            return;
        }
        *self.pending_disarm() = Some((deadline, DisarmPhase::WaitingForSession));
        // A grace ticket is not a live connection. Do not let it extend the
        // deadline or let a competing handshake take the slot after disconnect.
        match self.worker_exchange(&WorkerCommand::PrepareDisarm, Duration::from_secs(1)) {
            Some(WorkerReply::Snapshot(snapshot)) => {
                if snapshot
                    .active_session
                    .is_some_and(|s| s.state == "connected")
                {
                    return;
                }
            }
            None if self
                .worker
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some() =>
            {
                // A single timeout is not evidence of a disconnect. The usual
                // failed-exchange threshold retires an unresponsive worker.
                return;
            }
            _ => {}
        }
        self.disable_locked(&mut transition, Some(fallback), true);
    }

    fn supervisor_scope(&self) -> SettingsScope {
        if self.store.is_system_store() {
            SettingsScope::Admin
        } else {
            SettingsScope::LocalUser
        }
    }

    // The Session 0 supervisor has no pipe caller. Preserve the saved settings owner.
    fn save_config_for_owner(
        &self,
        fallback: Option<SettingsScope>,
        config: &HostConfig,
    ) -> Result<(), ServiceError> {
        let owner = preserved_options_scope(self.store.scoped_config()?);
        // A safety stop must not let a different console user claim an unowned host.
        let owner = owner.or_else(|| {
            fallback
                .filter(|caller| Self::host_claim_conflict(&self.store, *caller, None).is_none())
        });
        match owner {
            Some(owner) => self.store.save_config_in_scope(owner, config),
            None => self.store.turn_off_unowned(),
        }
    }

    // Called with transition and lifecycle held, including by the supervisor. Settings without
    // an owner get `fallback`. Without that they stay nobody's, and only their "on" goes.
    fn disable_locked(
        &self,
        transition: &mut HostTransition,
        fallback: Option<SettingsScope>,
        automatic: bool,
    ) -> Response {
        let persisted = {
            let mut cfg = self.config();
            cfg.enabled = false;
            let mut next = cfg.clone();
            let timer = if automatic {
                next.options.host_disarm_at_unix.take()
            } else {
                None
            };
            let result = if self.config_is_read(&cfg) {
                self.save_config_for_owner(fallback, &next)
            } else {
                self.keep_off.store(true, Ordering::Release);
                Err(ServiceError::Win32("host settings unavailable".into()))
            };
            if let Some(deadline) = timer {
                // Hosting stops now regardless of the write. Only persistence
                // can still be owed, never another stop for this expiry.
                self.spend_timer(transition, deadline);
            }
            if result.is_ok() {
                *cfg = next;
                *self.pending_disarm() = None;
                self.confirm_enabled.store(false, Ordering::Release);
            } else if let Some(deadline) = timer {
                *self.pending_disarm() = Some((deadline, DisarmPhase::StoringOff));
            }
            result
        };
        // Stop even if persistence failed. An expired deadline stays armed in
        // memory and on disk for another attempt on the next tick or restart.
        let event = if automatic {
            "hostDisarmed"
        } else {
            "hostDisabled"
        };
        let stored = persisted.is_ok();
        self.finish_disable_locked(transition, stored, stored.then_some(event));
        if transition.pending_reset {
            return Self::device_error();
        }
        if persisted.is_ok() {
            Response::Ack {
                ok: true,
                detail: "host disabled".into(),
            }
        } else {
            Response::Error {
                code: ErrorCode::Internal,
                message: "failed to persist host configuration".into(),
            }
        }
    }

    // Shared end of every path that turns hosting off. Called with transition
    // and lifecycle held, after `config.enabled` is cleared. Grants are retired
    // only once the worker is gone, or it could issue a new one. The caller
    // reports `transition.pending_reset`.
    fn finish_disable_locked(
        &self,
        transition: &mut HostTransition,
        stored: bool,
        event: Option<&'static str>,
    ) {
        // Supersede an activation whose Tailscale probe is still running.
        self.advance_generation(transition);
        self.stop_worker(crate::HostStop::Disconnect);
        self.settings_access.invalidate_remote_leases();
        self.record_disable(transition, stored, event);
    }

    fn record_disable(
        &self,
        transition: &mut HostTransition,
        stored: bool,
        event: Option<&'static str>,
    ) {
        if let Some(event) = event {
            self.store.audit(Access, event, None, "");
        }
        let retired = if stored {
            self.store.retire_after_stop()
        } else {
            self.store.retire_and_stay_off()
        };
        transition.pending_reset = retired.is_err();
    }

    pub(crate) fn set_host_enabled_with_options(
        &self,
        switch: impl Into<Switch>,
        initial_options: Option<&ServiceHostOptions>,
    ) -> Response {
        self.set_enabled_with(switch, initial_options, || {
            if is_running_as_system() && current_session() == Some(0) {
                verify_tailscale_ready().map(Some)
            } else {
                Ok(None)
            }
        })
    }

    fn set_enabled_with(
        &self,
        switch: impl Into<Switch>,
        initial_options: Option<&ServiceHostOptions>,
        probe: impl FnOnce() -> Result<Option<(String, Ipv4Addr)>, ServiceError>,
    ) -> Response {
        let switch = switch.into();
        if !switch.on {
            let Ok(caller) = self.store.write_scope() else {
                return scope_conflict(None);
            };
            // Counted before any waiting: a request that holds `transition` may itself
            // be waiting for a worker to start.
            let _off = Counted::new(&self.turning_off);
            let mut transition = self.transition.lock().unwrap_or_else(|e| e.into_inner());
            let _guard = self.lifecycle();
            let response = self.disable_locked(&mut transition, Some(caller), false);
            self.wake();
            return response;
        }
        let owner = || Ok(preserved_options_scope(self.store.scoped_config()?));
        self.activate_with(
            self.asked(switch),
            initial_options,
            probe,
            || Self::activation_scope(&self.store, owner, SettingsScope::active_console),
            |next| self.store.save_config(next),
        )
    }

    // `asked` comes from before any waiting: a timer that runs out meanwhile was
    // still valid when the owner asked.
    fn activate_with(
        &self,
        asked: Asked,
        initial_options: Option<&ServiceHostOptions>,
        probe: impl FnOnce() -> Result<Option<(String, Ipv4Addr)>, ServiceError>,
        activation_scope: impl Fn() -> Result<(SettingsScope, bool), Box<Response>>,
        save: impl FnOnce(&HostConfig) -> Result<(), ServiceError>,
    ) -> Response {
        let requested_at = asked.at;
        let mut transition = self.transition.lock().unwrap_or_else(|e| e.into_inner());
        // Reject a conflicting principal before changing device state or probing.
        let options_before_probe = {
            let cfg = self.config();
            if let Err(error) = activation_scope() {
                return *error;
            }
            if !self.config_is_read(&cfg) {
                return Self::config_error(&self.store);
            }
            if let Err(error) = self.options_as_shown(&cfg, &self.state_now(), asked.shown) {
                return *error;
            }
            (!cfg.enabled).then(|| cfg.options.clone())
        };
        if self.ended_since(asked, &transition) {
            return Self::superseded();
        }
        {
            // It may store the settings.
            let _guard = self.lifecycle();
            if !self.finish_pending_reset(&mut transition) {
                return Self::device_error();
            }
        }
        // Rejected requests must not supersede a valid probe already in flight.
        self.advance_generation(&mut transition);
        let generation = transition.generation;
        transition.requested_at = requested_at;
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
            return Self::superseded();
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
        let mut backoff = self.lifecycle();
        let live_update = {
            let mut cfg = self.config();
            // An explicit settings edit can complete while the CLI is running.
            let (scope, takeover) = match activation_scope() {
                Ok(value) => value,
                Err(error) => return *error,
            };
            if !self.config_is_read(&cfg) {
                return Self::config_error(&self.store);
            }
            // Never promote the preferences of another console user to machine-wide authority.
            let mut next = cfg.clone();
            next.options = match self.options_as_shown(&cfg, &self.state_now(), asked.shown) {
                Ok(options) => options,
                Err(error) => return *error,
            };
            // The elapsed time shown after a clock rollback is for display
            // only. Keep the deadline the worker is already waiting on.
            if cfg.enabled && next.options.host_disarm_at_unix.is_some() {
                next.options.host_disarm_at_unix = cfg.options.host_disarm_at_unix;
            }
            if takeover {
                if let Some(options) = initial_options {
                    next.options = options.clone();
                }
            } else if let Some(options) = initial_options
                .filter(|_| !cfg.enabled && options_before_probe.as_ref() == Some(&cfg.options))
            {
                next.options = options.clone();
                note_uac_choice(&mut next, cfg.options.allow_uac_control);
            }
            if !cfg.enabled {
                let now = now_unix();
                let timers = [&cfg.options, &next.options].map(|o| o.host_disarm_at_unix);
                if timers
                    .into_iter()
                    .flatten()
                    .any(|at| at > requested_at && at <= now)
                {
                    return Self::superseded();
                }
                // A timer that ran out earlier must not end what starts now.
                next.options
                    .host_disarm_at_unix
                    .take_if(|at| *at <= requested_at);
            }
            next.enabled = true;
            if let Err(error) = persist_with_scope(scope, || save(&next)) {
                return not_stored("failed to persist host configuration", &error, true);
            }
            if !cfg.enabled {
                *backoff = WorkerBackoff::default();
            }
            let update = cfg.enabled && (takeover || next.options != cfg.options);
            let update = update.then(|| next.options.clone());
            *cfg = next;
            self.confirm_enabled.store(false, Ordering::Release);
            update
        };

        // The two desktop launch attempts can outlast a request. The supervisor
        // owns startup and reports actual listener readiness through bind_ip.
        self.store.audit(Access, "hostEnabled", None, "");
        self.wake();
        if let Some(options) = live_update {
            return self.sync_security(WorkerCommand::update_options(options), "host enabled");
        }
        Response::Ack {
            ok: true,
            detail: "host enabled".into(),
        }
    }

    /// A tag registry can predate hosting. An ordinary option must leave
    /// a machine-wide claim intact and never take another account's claim.
    fn initial_option_owner(
        store: &HostStore,
        caller: SettingsScope,
    ) -> Result<SettingsScope, Box<Response>> {
        if !matches!(caller, SettingsScope::Console(_)) || !store.is_system_store() {
            return Ok(caller);
        }
        match store.scoped_peer_tag_policy() {
            Ok((Some(owner @ SettingsScope::Console(_)), _)) if owner != caller => {
                Err(Box::new(scope_conflict(Some(owner))))
            }
            Ok((owner, _)) => Ok(owner.unwrap_or(caller)),
            Err(_) => Err(Box::new(Self::denial_response(UNAVAILABLE_DENIAL))),
        }
    }

    /// Enabling hosting or replacing its options still requires the actual owner.
    fn host_claim_conflict(
        store: &HostStore,
        caller: SettingsScope,
        preserved: Option<SettingsScope>,
    ) -> Option<Response> {
        if preserved.is_some() {
            return None;
        }
        match Self::initial_option_owner(store, caller) {
            Ok(owner) if owner != caller => Some(scope_conflict(Some(owner))),
            Ok(_) => None,
            Err(denial) => Some(*denial),
        }
    }

    fn activation_scope(
        store: &HostStore,
        read_owner: impl FnOnce() -> Result<Option<SettingsScope>, ServiceError>,
        active_console: impl FnOnce() -> Option<SettingsScope>,
    ) -> Result<(SettingsScope, bool), Box<Response>> {
        let caller = store.write_scope().map_err(|_| scope_conflict(None))?;
        let preserved = read_owner().map_err(|_| Self::config_error(store))?;
        if let Some(denial) = Self::host_claim_conflict(store, caller, preserved) {
            return Err(Box::new(denial));
        }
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
        let sync_policy = self.store.is_system_store() && is_running_as_system();
        self.set_unattended_pin_with(
            enabled,
            pin,
            || self.store.write_scope(),
            || self.store.scoped_config(),
            |scope, cfg| self.store.save_config_in_scope(scope, cfg),
            |cred| self.store.save_pin(cred),
            || self.store.clear_pin(),
            sync_policy,
            || self.allow_uac_control(),
            store::set_uac_control_policy,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn set_unattended_pin_with(
        &self,
        enabled: bool,
        pin: Option<&str>,
        read_caller: impl FnOnce() -> Result<SettingsScope, ServiceError>,
        read_config: impl FnOnce() -> Result<Option<(SettingsScope, HostConfig)>, ServiceError>,
        mut save_config: impl FnMut(SettingsScope, &HostConfig) -> Result<(), ServiceError>,
        save_pin: impl FnOnce(&PinCredential) -> Result<(), ServiceError>,
        clear_pin: impl FnOnce() -> Result<(), ServiceError>,
        sync_policy: bool,
        read_uac_policy: impl FnOnce() -> bool,
        mut write_uac_policy: impl FnMut(bool) -> Result<(), ServiceError>,
    ) -> Response {
        let _guard = self.lifecycle();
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
        let pin_caller = read_caller().ok();
        let owner = self
            .store
            .scoped_pin()
            .map(|pin| pin.map(|(scope, _)| scope));
        let had_pin = matches!(owner, Ok(Some(_)));
        if let Some(refusal) = pin_owner_conflict(pin_caller, owner) {
            return refusal;
        }
        if !enabled {
            // Every change of that protection waits for the lock held here.
            let lowers = self.store.settings_need_pin().unwrap_or(true);
            crate::caller::changes_access(AccessChange::new(true, lowers));
        }
        let Ok((devices, taken)) = self.store.take_device_grants() else {
            return Self::device_error();
        };
        let updated_options = match self.store_unattended_pin(
            credential,
            had_pin,
            pin_caller,
            read_config,
            &mut save_config,
            save_pin,
            clear_pin,
            sync_policy,
            read_uac_policy,
            &mut write_uac_policy,
        ) {
            Ok(options) => options,
            Err(failure) => {
                // The old PIN still applies, and so do the devices it enrolled.
                let restored = self.store.restore_device_grants(&devices, taken);
                return match *failure {
                    Response::Error { code, message } if restored.is_err() => Response::Error {
                        code,
                        message: store::devices_lost(&message),
                    },
                    failure => failure,
                };
            }
        };

        self.replace_pin.store(false, Ordering::Release);
        self.settings_access.pin_replaced();
        self.store.audit(
            Access,
            "pinChanged",
            None,
            if enabled { "enabled" } else { "disabled" },
        );
        let pin_sync = self.sync_security(WorkerCommand::ReloadPin, "unattended access updated");
        if matches!(pin_sync, Response::Error { .. }) {
            return pin_sync;
        }
        if let Some(options) = updated_options {
            return self.sync_security(
                WorkerCommand::update_options(options),
                "unattended access updated",
            );
        }
        pin_sync
    }

    /// Persist or remove the PIN with everything that depends on it. `had_pin`: there is one
    /// that can be read. On failure all of it is put back. Returns the options to push to the
    /// worker, if any.
    #[allow(clippy::too_many_arguments)]
    fn store_unattended_pin(
        &self,
        credential: Option<PinCredential>,
        had_pin: bool,
        pin_caller: Option<SettingsScope>,
        read_config: impl FnOnce() -> Result<Option<(SettingsScope, HostConfig)>, ServiceError>,
        save_config: &mut impl FnMut(SettingsScope, &HostConfig) -> Result<(), ServiceError>,
        save_pin: impl FnOnce(&PinCredential) -> Result<(), ServiceError>,
        clear_pin: impl FnOnce() -> Result<(), ServiceError>,
        sync_policy: bool,
        read_uac_policy: impl FnOnce() -> bool,
        write_uac_policy: &mut impl FnMut(bool) -> Result<(), ServiceError>,
    ) -> Result<Option<ServiceHostOptions>, Box<Response>> {
        let failed = |message: &str, back| Box::new(change_failed(message, back));
        let internal = |message: &str| failed(message, true);
        let enabled = credential.is_some();
        // Security invariants (R2 + R3):
        // - Fail-Closed: sever `pre_login_origin` BEFORE persisting a rotated Admin PIN so a
        //   crash or config write error can never pair a new Admin PIN with an old Console origin.
        // - When clearing the PIN, restore `pre_login_prev_uac` (never re-enabling an explicitly
        //   disabled UAC policy) on both HostConfig and HKLM policy.
        let needs_config_check = !enabled || matches!(pin_caller, Some(SettingsScope::Admin));
        let uac_before = read_uac_policy();
        let mut config_update: Option<(SettingsScope, HostConfig, HostConfig, Option<bool>)> = None;
        if needs_config_check {
            let stored_cfg =
                read_config().map_err(|_| Box::new(Self::config_error(&self.store)))?;
            if !self.config_is_read(&self.config()) {
                return Err(Box::new(Self::config_error(&self.store)));
            }
            if let Some((scope @ (SettingsScope::Admin | SettingsScope::LocalUser), prev_cfg)) =
                stored_cfg
            {
                let mut next_cfg = prev_cfg.clone();
                // As in set_permission_with: never turn hosting back on.
                next_cfg.enabled &= self.is_enabled();
                let mut dirty = false;
                let mut restored_uac = None;
                if next_cfg.pre_login_origin.take().is_some() {
                    dirty = true;
                }
                if !enabled
                    && (next_cfg.pre_login_access_enabled || next_cfg.pre_login_prev_uac.is_some())
                {
                    let target_uac = uac_before
                        && next_cfg
                            .pre_login_prev_uac
                            .unwrap_or(next_cfg.options.allow_uac_control);
                    next_cfg.pre_login_access_enabled = false;
                    next_cfg.pre_login_prev_uac = None;
                    next_cfg.options.allow_uac_control = target_uac;
                    restored_uac = Some(target_uac);
                    dirty = true;
                }
                if dirty {
                    config_update = Some((scope, prev_cfg, next_cfg, restored_uac));
                }
            }
        }

        let mut uac_mutated = false;
        if let Some((cfg_scope, _, ref next_cfg, restored_uac)) = config_update {
            if let Some(target_uac) = restored_uac {
                if sync_policy && target_uac != uac_before {
                    write_uac_policy(target_uac)
                        .map_err(|_| internal("failed to restore UAC control policy"))?;
                    uac_mutated = true;
                }
            }
            if let Err(error) = save_config(cfg_scope, next_cfg) {
                let back = !uac_mutated || write_uac_policy(uac_before).is_ok();
                return Err(Box::new(not_stored(
                    "failed to update pre-login host configuration",
                    &error,
                    back,
                )));
            }
        }
        let mut undo_config = || {
            let mut back = true;
            if let Some((cfg_scope, ref prev_cfg, _, _)) = config_update {
                back = save_config(cfg_scope, prev_cfg).is_ok();
            }
            back & (!uac_mutated || write_uac_policy(uac_before).is_ok())
        };

        // Invariant I6 (crash-safe write order): when clearing the PIN, downgrade
        // any PIN-dependent LocalSettingsAuth BEFORE removing `pin.bin`.
        let mut lowered = None;
        let mut key_owner = None;
        if !enabled {
            match self.store.downgrade_settings_protection_without_pin() {
                Ok(value) => lowered = value,
                Err(err) => {
                    let back = undo_config();
                    return Err(match err {
                        ServiceError::AccessDenied(message) if back => Box::new(Response::Error {
                            code: ErrorCode::Unauthorized,
                            message,
                        }),
                        err => failed(&err.to_string(), back),
                    });
                }
            }
        }
        let undo_policy = |lowered| {
            // Only a PIN can satisfy the old policy. It is still there, as it was not removed.
            let Some(lowered) = lowered else { return true };
            had_pin && self.store.restore_settings_protection(lowered).is_ok()
        };
        // Pre-login access ends with its PIN, so the key is machine-wide no more.
        if !enabled {
            match self.store.demote_totp_owner() {
                Ok(owner) => key_owner = owner,
                Err(_) => {
                    let back = undo_policy(lowered) & undo_config();
                    return Err(failed(
                        "failed to update pre-login host configuration",
                        back,
                    ));
                }
            }
        }
        let pin_res = if let Some(cred) = credential {
            save_pin(&cred).map_err(|error| ("failed to persist PIN configuration", error))
        } else {
            clear_pin().map_err(|error| ("failed to clear PIN configuration", error))
        };
        if let Err((msg, error)) = pin_res {
            let mut back = key_owner.is_none() || self.store.promote_totp_owner(key_owner).is_ok();
            back &= undo_policy(lowered);
            back &= undo_config();
            return Err(Box::new(not_stored(msg, &error, back)));
        }

        Ok(config_update.and_then(|(_, _, next_cfg, restored_uac)| {
            let options = restored_uac.map(|_| next_cfg.options.clone());
            *self.config() = next_cfg;
            options
        }))
    }

    /// Completes a device reset that is still owed. Hosting must not start before.
    fn finish_pending_reset(&self, transition: &mut HostTransition) -> bool {
        if transition.pending_reset && self.store.invalidate_device_grants().is_err()
            || self.store.finish_device_reset().is_err()
        {
            return false;
        }
        transition.pending_reset = false;
        true
    }

    fn device_error() -> Response {
        Response::Error {
            code: ErrorCode::Internal,
            message: "Device access update failed".into(),
        }
    }

    pub(crate) fn security_log(&self) -> Result<Response, ServiceError> {
        Ok(Response::SecurityLog {
            entries: self.store.read_security_log(now_unix())?,
        })
    }

    pub(crate) fn clear_security_log(
        &self,
        actor_label: &str,
        _grant: &SettingsGrant,
    ) -> Result<Response, ServiceError> {
        // The process is SYSTEM even for a standard user's pipe request.
        // Only the authenticated request scope is evidence of elevation.
        if self.store.is_system_store() && self.store.write_scope()? != SettingsScope::Admin {
            return Err(ServiceError::AccessDenied(
                "administrator required to clear security log".into(),
            ));
        }
        let now = now_unix();
        self.store.clear_with_tombstone(actor_label, now)?;
        Ok(Response::SecurityLog {
            entries: self.store.read_security_log(now)?,
        })
    }

    pub(crate) fn totp_status(&self) -> Result<Response, ServiceError> {
        Ok(Response::TotpStatusResponse {
            status: self.store.totp_status()?,
        })
    }

    pub(crate) fn start_totp_setup(&self, host_label: &str) -> Result<Response, ServiceError> {
        self.store.write_scope()?;
        let mut secret = HostStore::generate_setup_secret()?;
        // The offline QR encoder fits up to 106 bytes. Shorten only the label
        // at a character boundary, never the issuer or the secret.
        let mut label = host_label.trim();
        if label.chars().any(char::is_control) {
            return Err(ServiceError::AccessDenied("Invalid host label".into()));
        }
        label = &label[..label.floor_char_boundary(106)];
        let mut uri = loop {
            let uri = HostStore::otpauth_uri(label, &secret)?;
            if uri.len() <= 106 {
                break uri;
            }
            label = &label[..label.floor_char_boundary(label.len() - 1)];
        };
        let mut svg = HostStore::qr_svg(&uri)?;
        Ok(Response::TotpSetupChallenge {
            secret_base32: std::mem::take(&mut *secret),
            otpauth_uri: std::mem::take(&mut *uri),
            qr_svg: std::mem::take(&mut *svg),
        })
    }

    pub(crate) fn confirm_totp_setup(
        &self,
        secret: &str,
        code: &str,
        mode: UnattendedAuthMode,
    ) -> Result<Response, ServiceError> {
        let _guard = self.lifecycle();
        let now = now_unix();
        // Check only the candidate supplied by this request, never the stored
        // key. A typo must not prompt for elevation or retire device grants.
        if !HostStore::verify_totp_candidate(secret, code, now) {
            return Err(ServiceError::AccessDenied(
                "Invalid authenticator code".into(),
            ));
        }
        self.require_pin_owner_for(mode)?;
        self.store
            .change_sign_in(|store| store.confirm_totp_enrollment(secret, code, mode, now))?;
        self.auth_policy_updated("totpConfigured")
    }

    pub(crate) fn set_unattended_auth_mode(
        &self,
        mode: UnattendedAuthMode,
    ) -> Result<Response, ServiceError> {
        let mut transition = self.transition.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = self.lifecycle();
        // The store enforces enrollment for both OTP modes. PIN modes may be
        // selected before a PIN is set, but cannot authenticate without one.
        self.require_pin_owner_for(mode)?;
        // Nobody signs in under other rules than before, so nobody has to do it again.
        // A reset of the devices that could not even be noted on disk is only known here.
        if !transition.pending_reset && self.store.keeps_unattended_auth_mode(mode)? {
            return self.totp_status();
        }
        self.store
            .change_sign_in(|store| store.set_unattended_auth_mode(mode))?;
        // This was that reset.
        transition.pending_reset = false;
        self.auth_policy_updated("unattendedAuthChanged")
    }

    /// An OTP replaces the PIN or makes it insufficient, so only those who may replace
    /// the PIN may ask for one. With pre-login access on, a key alone must also open the
    /// sign-in screen, which the key of a standard account cannot do.
    fn require_pin_owner_for(&self, mode: UnattendedAuthMode) -> Result<(), ServiceError> {
        if mode == UnattendedAuthMode::PinOnly || !self.store.is_system_store() {
            return Ok(());
        }
        let caller = self.store.write_scope()?;
        if caller == SettingsScope::Admin {
            return Ok(());
        }
        let (pre_login, origin) = {
            let cfg = self.config();
            // They tell whether the PIN of this account was only borrowed.
            if !self.config_is_read(&cfg) {
                return Err(self.store.config_unread());
            }
            (cfg.pre_login_access_enabled, cfg.pre_login_origin)
        };
        // Pre-login access only borrowed this PIN from the caller.
        let lent = match (caller, origin) {
            (SettingsScope::Console(id), Some(PreLoginOrigin::Console(from))) => id == from,
            _ => false,
        };
        if pre_login && lent && mode == UnattendedAuthMode::PinAndTotp {
            return Ok(());
        }
        let owner = self.store.scoped_pin()?.map(|(scope, _)| scope);
        let refusal = if pre_login {
            Some(scope_conflict(Some(SettingsScope::Admin)))
        } else {
            pin_owner_conflict(Some(caller), Ok(owner))
        };
        match refusal {
            Some(Response::Error { message, .. }) => Err(ServiceError::AccessDenied(message)),
            _ => Ok(()),
        }
    }

    /// Give a key that was machine-wide for pre-login access back to its account.
    /// Damaged OTP data must not keep that access on: such a key opens nothing.
    fn give_key_back(&self) -> Result<Option<SettingsScope>, Box<Response>> {
        match self.store.demote_totp_owner() {
            Ok(owner) => Ok(owner),
            Err(err) if store::totp_otc::is_corrupt_record(&err) => {
                tracing::warn!(%err, "authenticator scope was not given back");
                Ok(None)
            }
            Err(_) => Err(Box::new(Response::Error {
                code: ErrorCode::Internal,
                message: "failed to give the authenticator back to its account".into(),
            })),
        }
    }

    pub(crate) fn disable_totp(&self) -> Result<Response, ServiceError> {
        let _guard = self.lifecycle();
        // clear_secret atomically resets the mode to PinOnly.
        self.store.change_sign_in(HostStore::clear_secret)?;
        self.auth_policy_updated("totpDisabled")
    }

    fn auth_policy_updated(&self, event: &'static str) -> Result<Response, ServiceError> {
        self.settings_access.invalidate_all_leases();
        // Retire resume proofs and handshakes begun under the old policy.
        let sync = self.sync_security(WorkerCommand::ReloadPin, "authentication policy updated");
        self.store.audit(Access, event, None, "");
        match sync {
            Response::Ack { ok: true, .. } => self.totp_status(),
            error => Ok(error),
        }
    }

    pub(crate) fn issue_one_time_code(
        &self,
        ttl_secs: u64,
        view_only: bool,
    ) -> Result<Response, ServiceError> {
        let issued = self
            .store
            .issue_one_time_code(ttl_secs, view_only, now_unix())?;
        self.store.audit(
            Access,
            "oneTimeCodeIssued",
            None,
            if view_only { "viewOnly" } else { "control" },
        );
        Ok(Response::OneTimeCodeIssuedResponse { issued })
    }

    pub(crate) fn list_one_time_codes(&self) -> Result<Response, ServiceError> {
        Ok(Response::OneTimeCodes {
            codes: self.store.list_active_codes(now_unix())?,
        })
    }

    pub(crate) fn revoke_one_time_code(&self, id: &str) -> Result<Response, ServiceError> {
        if self.store.revoke_one_time_code(id)? {
            self.store.audit(Access, "oneTimeCodeRevoked", None, "");
        }
        self.list_one_time_codes()
    }

    /// Refuses a change that gives more access while the host settings are unread.
    /// The app reads a host snapshot after a change and cannot get one then, so it
    /// would report a failure although the change was saved. A stricter policy is
    /// still saved: the app keeps that one in any case.
    fn refuse_to_loosen(&self, loosens: bool) -> Option<Response> {
        (loosens && !self.config_is_read(&self.config()))
            .then(|| Self::denial_response(UNAVAILABLE_DENIAL))
    }

    pub fn set_remember_policy(&self, enabled: bool) -> Response {
        let _guard = self.lifecycle();
        if let Some(refused) = self.refuse_to_loosen(enabled) {
            return refused;
        }
        match self.store.set_remember_policy(enabled) {
            Ok(()) => {
                self.store.audit(
                    Access,
                    "rememberPolicyChanged",
                    None,
                    if enabled { "enabled" } else { "disabled" },
                );
                let detail = "Device access policy updated";
                if !enabled {
                    return self.sync_security(WorkerCommand::RevokeAllDeviceLeases, detail);
                }
                Response::Ack {
                    ok: true,
                    detail: detail.into(),
                }
            }
            Err(_) => Self::device_error(),
        }
    }

    pub fn revoke_remembered_device(&self, id: &str) -> Response {
        let _guard = self.lifecycle();
        match self.store.revoke_remembered_device(id) {
            Ok(()) => {
                self.store.audit(Access, "deviceRevoked", None, "");
                self.sync_security(
                    WorkerCommand::RevokeDeviceLease { id: id.to_owned() },
                    "Device access revoked",
                )
            }
            Err(_) => Self::device_error(),
        }
    }

    pub fn set_peer_inbound_policy(
        &self,
        network: &str,
        peer_id: &str,
        peer_name: &str,
        peer_ip: &str,
        policy: PeerInboundPolicy,
    ) -> Response {
        let _guard = self.lifecycle();
        let loosens = self.store.loosens_peer_policy(network, peer_id, policy);
        if let Some(refused) = self.refuse_to_loosen(loosens) {
            return refused;
        }
        crate::caller::changes_access(AccessChange::new(!loosens, loosens));
        let Ok(change) = self
            .store
            .change_peer_inbound_policy(network, peer_id, peer_name, peer_ip, policy)
        else {
            return Self::device_error();
        };
        self.store.audit(
            Access,
            "peerPolicyChanged",
            Some((peer_id, peer_name, peer_ip)),
            match change.effective {
                EffectiveInboundPolicy::Normal => "normal",
                EffectiveInboundPolicy::AlwaysApprove => "alwaysApprove",
                EffectiveInboundPolicy::Blocked => "blocked",
            },
        );
        // Act on the effective policy. Clearing a `Trusted` rule evicts the peer
        // when the host-wide default is strict.
        let network = change.affected_network(network);
        let revoke = || {
            self.store
                .revoke_remembered_for_peer_with_retry(network, peer_id)
        };
        if change.effective == EffectiveInboundPolicy::Normal {
            self.settings_access.invalidate_remote_leases();
            // P2-1: Prevent a grant that survived an earlier revoke error from resurrecting.
            let revoked = !change.revoke || revoke().is_ok();
            // Only re-evaluate live UAC scope when remote settings protection is active,
            // preserving zero extra worker IPC under default AllowAll (Invariant I1).
            // If that cannot be told now, the worker looks at it itself.
            if !self
                .store
                .settings_enforcement()
                .is_ok_and(|s| s.policy.remote == RemoteSettingsAccess::AllowAll)
            {
                let options = self.config().options.clone();
                let sync = self.sync_security(
                    WorkerCommand::update_options(options),
                    "Peer access policy updated",
                );
                if matches!(sync, Response::Error { .. }) {
                    return sync;
                }
            }
            if !revoked {
                return Self::device_error();
            }
            return Response::Ack {
                ok: true,
                detail: "Peer access policy updated".into(),
            };
        }
        self.settings_access.invalidate_remote_leases();
        self.enforce_policy(
            WorkerCommand::EnforcePeerPolicy {
                network: network.to_owned(),
                peer_id: peer_id.to_owned(),
                policy: change.effective,
            },
            "Peer access policy updated",
            revoke,
        )
    }

    pub fn set_default_inbound_policy(&self, policy: DefaultInboundPolicy) -> Response {
        let _guard = self.lifecycle();
        let loosens = self
            .store
            .default_inbound_policy()
            .map_or(true, |current| policy.strictness() < current.strictness());
        if let Some(refused) = self.refuse_to_loosen(loosens) {
            return refused;
        }
        crate::caller::changes_access(AccessChange::new(!loosens, loosens));
        if self.store.change_default_inbound_policy(policy).is_err() {
            return Self::device_error();
        }
        self.store.audit(
            Access,
            "defaultPolicyChanged",
            None,
            if policy == DefaultInboundPolicy::AllowAll {
                "allowAll"
            } else {
                "restricted"
            },
        );
        let detail = "Default access policy updated";
        if policy == DefaultInboundPolicy::AllowAll {
            return Response::Ack {
                ok: true,
                detail: detail.into(),
            };
        }
        self.enforce_policy(WorkerCommand::EnforceDefaultPolicy, detail, || {
            self.store.revoke_disallowed_remembered_with_retry()
        })
    }

    pub(super) fn set_peer_tag_policy(
        &self,
        policy: &PeerTagPolicy,
        authorize: impl Fn() -> Result<SettingsGrant, AccessDenial>,
    ) -> Response {
        self.set_peer_tag_policy_with(policy, authorize, || {
            let status = CliTailscaleClient::new().verified_local_status().ok()?;
            Some((status.tailnet_name?, status.tag_dns_suffix?))
        })
    }

    fn set_peer_tag_policy_with(
        &self,
        policy: &PeerTagPolicy,
        authorize: impl Fn() -> Result<SettingsGrant, AccessDenial>,
        current_network: impl FnOnce() -> Option<(String, String)>,
    ) -> Response {
        let check = || -> Result<_, Box<Response>> {
            if self.stop_flag.load(Ordering::Acquire) {
                return Err(Box::new(Self::denial_response(UNAVAILABLE_DENIAL)));
            }
            let unavailable = |_| Box::new(Self::denial_response(UNAVAILABLE_DENIAL));
            let caller = self.store.write_scope().map_err(unavailable)?;
            if !store::totp_otc::active_scope(caller) {
                return Err(Box::new(Self::state_changed()));
            }
            let host_owner = if self.store.is_system_store() {
                self.store
                    .scoped_config()
                    .map_err(unavailable)?
                    .map(|(owner, cfg)| shared_host_owner(owner, &cfg))
            } else {
                None
            };
            let (tag_owner, prior) = self.store.scoped_peer_tag_policy().map_err(unavailable)?;
            // Tags use the settings gate, not the host's elevation policy.
            // Preserve named owners, including a host lent to pre-login access.
            for owner in [host_owner, tag_owner].into_iter().flatten() {
                if let Some(denial) = shared_edit_conflict(caller, owner) {
                    return Err(Box::new(denial));
                }
            }
            let grant = authorize().map_err(|denial| Box::new(Self::denial_response(denial)))?;
            Ok((grant, host_owner, prior))
        };
        // Reject an unauthorized caller before invoking the CLI. Neither the
        // lifecycle nor any worker/session lock is held during the probe.
        let (before, prior_before) = match check() {
            Ok((grant, _, prior)) => (grant, prior),
            Err(error) => return *error,
        };
        // Two tailnets may use the same name. Both values must come from
        // the same verified local status, including when the name is unchanged.
        // Pausing or deactivating the last rule can keep a saved scope offline.
        // A new registry must be bound even if all its tags start inactive.
        let needs_network = policy.is_restricted()
            || (policy.has_entries()
                && (policy.network != prior_before.network
                    || policy.dns_suffix != prior_before.dns_suffix));
        if needs_network
            && !current_network()
                .is_some_and(|(name, suffix)| name == policy.network && suffix == policy.dns_suffix)
        {
            return Self::state_changed();
        }

        let _guard = self.lifecycle();
        let _turn = (self.unlock_or_resume.lock()).unwrap_or_else(|e| e.into_inner());
        // The viewer, the console owner, the settings lock and the prior
        // policy may all have changed during the probe or the wait above.
        let (grant, host_owner, prior) = match check() {
            Ok((grant, _, _)) if grant != before => return Self::state_changed(),
            Err(error) => return *error,
            Ok(checked) => checked,
        };
        let detail = "Peer tag policy updated";
        if policy.same_rules(&prior) {
            return Response::Ack {
                ok: true,
                detail: detail.into(),
            };
        }
        // Do not undo a concurrent toggle or replace a newly bound registry
        // with a change authorized against a different snapshot.
        if !prior.same_rules(&prior_before) {
            return Self::state_changed();
        }
        let loosens = policy.loosens(&prior);
        let narrows = prior.loosens(policy);
        if let Some(refused) = self.refuse_to_loosen(loosens) {
            return refused;
        }
        // Service exit publishes stop before waiting for lifecycle. It may
        // have begun during the last worker exchange or the store reads.
        if self.stop_flag.load(Ordering::Acquire) {
            return Self::denial_response(UNAVAILABLE_DENIAL);
        }
        crate::caller::changes_access(AccessChange::new(narrows, loosens));
        if self
            .store
            .save_peer_tag_policy(policy, Some((&grant, host_owner)))
            .is_err()
        {
            return Self::denial_response(UNAVAILABLE_DENIAL);
        }
        self.settings_access.invalidate_remote_leases();
        let enforced = self.sync_security(WorkerCommand::EnforcePeerTagPolicy, detail);
        self.store.audit(
            Access,
            "peerTagPolicyChanged",
            None,
            if policy.is_restricted() {
                "restricted"
            } else {
                "disabled"
            },
        );
        enforced
    }

    /// Whether lifting a view-only limit would change nothing although one is stored. It
    /// stays, because the same ID can be another PC in another tailnet.
    fn limited_only_elsewhere(&self, network: &str, peer_id: &str) -> bool {
        self.store
            .peer_view_only(network, peer_id)
            .is_ok_and(|limited| !limited)
            && self.store.peer_inbound_rules().is_ok_and(|rules| {
                rules
                    .iter()
                    .any(|r| r.peer_id == peer_id && r.view_only_only)
            })
    }

    pub(crate) fn set_peer_view_only(
        &self,
        network: &str,
        peer_id: &str,
        peer_name: &str,
        peer_ip: &str,
        view_only_only: bool,
    ) -> Response {
        let guard = self.lifecycle();
        if let Some(refused) = self.refuse_to_loosen(!view_only_only) {
            return refused;
        }
        if !view_only_only && self.limited_only_elsewhere(network, peer_id) {
            return Response::Error {
                code: ErrorCode::Internal,
                message: "The view-only limit belongs to another tailnet".into(),
            };
        }
        if self
            .store
            .set_peer_view_only(network, peer_id, peer_name, peer_ip, view_only_only)
            .is_err()
        {
            return Self::device_error();
        }
        // Check identity and control rights under the worker's session lock.
        // A separate snapshot + Disconnect could evict a replacement session.
        let sync = view_only_only.then(|| {
            self.sync_security(
                WorkerCommand::EnforcePeerViewOnly {
                    network: network.to_owned(),
                    peer_id: peer_id.to_owned(),
                },
                "Peer view-only policy enforced",
            )
        });
        self.store.audit(
            Access,
            "peerViewOnlyChanged",
            Some((peer_id, peer_name, peer_ip)),
            if view_only_only {
                "enabled"
            } else {
                "disabled"
            },
        );
        drop(guard);
        match sync {
            Some(error @ Response::Error { .. }) => error,
            _ => match self.get_host_snapshot() {
                // The policy is saved, even if the other settings cannot be read now.
                Response::Error { .. } => Response::Ack {
                    ok: true,
                    detail: "peer policy saved".into(),
                },
                snapshot => snapshot,
            },
        }
    }

    // P0-1: Always evict sessions BEFORE revoking grants, and revoke even if that failed,
    // so a busy or damaged remembered-host store can never keep a refused peer connected.
    fn enforce_policy(
        &self,
        command: WorkerCommand,
        detail: &str,
        revoke: impl FnOnce() -> Result<usize, ServiceError>,
    ) -> Response {
        let enforced = self.sync_security(command, detail);
        let revoked = revoke();
        if matches!(enforced, Response::Error { .. }) {
            return enforced;
        }
        if revoked.is_err() {
            return Self::device_error();
        }
        enforced
    }

    pub fn respond_approval(&self, request_id: &str, allow: bool, remember: bool) -> Response {
        if !valid_approval_id(request_id) {
            return Response::Ack {
                ok: false,
                detail: "invalid approval identifier".into(),
            };
        }
        let command = WorkerCommand::RespondApproval {
            request_id: request_id.to_owned(),
            allow,
            remember,
            // A refusal is always good, however late it is.
            expires: allow.then(|| worker_ticks().wrapping_add(APPROVAL_VALID_MS)),
        };
        self.session_command(command, "no pending approval")
    }

    /// `session_id`: the session that the user saw. Older apps do not say.
    pub fn disconnect_host_session(&self, session_id: Option<&str>) -> Response {
        let command = |session_id| WorkerCommand::Disconnect { session_id };
        let response = self.command_for_seen(session_id, command);
        self.wake();
        response
    }

    /// `pause`: the only pause that this may end, as the worker counts them.
    pub fn set_host_privacy_paused(
        &self,
        paused: bool,
        session_id: Option<&str>,
        pause: Option<u64>,
    ) -> Response {
        let command = |session_id| WorkerCommand::SetPrivacyPaused {
            paused,
            session_id,
            pause,
            // A pause is always good, however late it is.
            expires: (!paused).then(|| worker_ticks().wrapping_add(APPROVAL_VALID_MS)),
        };
        // A pause is good for whoever is connected. Only one session may be shown again.
        if paused {
            self.session_command(command(None), NO_SESSION)
        } else {
            let _turn = (self.unlock_or_resume.lock()).unwrap_or_else(|e| e.into_inner());
            self.command_for_seen(session_id, |id| command(Some(id)))
        }
    }

    /// Sends a command for the session that the user saw. If the app does not say which one,
    /// that is the one that it was told of last. Asks the worker if there was none.
    fn command_for_seen(
        &self,
        named: Option<&str>,
        command: impl FnOnce(String) -> WorkerCommand,
    ) -> Response {
        let last = || {
            let worker = self.worker.lock().unwrap_or_else(|e| e.into_inner());
            worker.as_ref().and_then(|w| w.seen_session.clone())
        };
        let seen = named.map(str::to_owned).or_else(last);
        let id = match seen {
            Some(id) => id,
            None => match self.active_session_and_pending() {
                Ok((Some(active), _)) => active.session.session_id,
                Ok((None, _)) => {
                    return Response::Ack {
                        ok: false,
                        detail: NO_SESSION.into(),
                    }
                }
                Err(_) => return Self::no_answer(),
            },
        };
        self.session_command(command(id), NO_SESSION)
    }

    /// The worker may still carry the command out, or have done so already.
    fn no_answer() -> Response {
        Response::Error {
            code: ErrorCode::Internal,
            message: "host worker did not answer".into(),
        }
    }

    /// `none`: what to say if there is no worker, and so nothing the command is for.
    fn session_command(&self, command: WorkerCommand, none: &str) -> Response {
        match self.worker_exchange(&command, Duration::from_secs(3)) {
            Some(WorkerReply::Ack { ok, detail }) => Response::Ack { ok, detail },
            Some(WorkerReply::Error { message }) => Response::Error {
                code: ErrorCode::Internal,
                message,
            },
            _ if self.worker_gone() => Response::Ack {
                ok: false,
                detail: none.into(),
            },
            _ => Self::no_answer(),
        }
    }

    pub(crate) fn set_host_options(&self, change: impl Into<OptionsChange>) -> Response {
        let sync_policy = self.store.is_system_store() && is_running_as_system();
        self.set_host_options_with_policy(
            change,
            || self.store.write_scope(),
            || Ok(preserved_options_scope(self.store.scoped_config()?)),
            |scope, next| self.store.save_config_in_scope(scope, next),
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
        save: impl FnMut(SettingsScope, &HostConfig) -> Result<(), ServiceError>,
    ) -> Response {
        self.set_host_options_with_policy(options, read_caller, read_scope, save, false, |_| Ok(()))
    }

    #[allow(clippy::too_many_arguments)]
    fn set_host_options_with_policy(
        &self,
        change: impl Into<OptionsChange>,
        read_caller: impl FnOnce() -> Result<SettingsScope, ServiceError>,
        read_scope: impl FnOnce() -> Result<Option<SettingsScope>, ServiceError>,
        mut save: impl FnMut(SettingsScope, &HostConfig) -> Result<(), ServiceError>,
        sync_policy: bool,
        mut write_policy: impl FnMut(bool) -> Result<(), ServiceError>,
    ) -> Response {
        let OptionsChange {
            options,
            was,
            state: shown,
        } = change.into();
        let uac_meant =
            (was.as_ref()).is_none_or(|w| w.allow_uac_control != options.allow_uac_control);
        let _guard = self.lifecycle();
        // Under the lock, so that what is judged is what gets stored.
        let request = Request::SetHostOptions {
            options: options.clone(),
            was: was.clone(),
            state: shown,
        };
        if let Err(denial) = self.authorize_settings_request(&request) {
            return Self::denial_response(denial);
        }
        let stored = |options| {
            self.store.audit(Access, "hostOptionsChanged", None, "");
            self.wake();
            self.sync_security(
                WorkerCommand::update_options(options),
                "host options updated",
            )
        };
        let options = {
            let mut cfg = self.config();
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
                Ok(scope) if self.config_is_read(&cfg) => scope,
                _ => return Self::config_error(&self.store),
            };
            let prev_policy = if shown.is_some() {
                let Ok(stored) = self.store.scoped_config() else {
                    return Self::config_error(&self.store);
                };
                let at = StateAt::now(Some(stored.as_ref().map(|(scope, _)| *scope)));
                if matches!(caller, SettingsScope::Console(_)) && at.active != Some(caller) {
                    return Self::state_changed();
                }
                // The first checked switch can create a disabled config for a
                // machine-wide registry. The token distinguishes it from a saved host.
                let admin = match (preserved, at.owner) {
                    (Some(SettingsScope::Admin), Some(Some(SettingsScope::Admin))) => true,
                    (None, Some(None)) => {
                        matches!(self.store.host_claim_scope(), Ok(HostSettingsScope::Admin))
                    }
                    _ => false,
                };
                if !admin {
                    return Self::state_changed();
                }
                let live = match self.options_as_shown(&cfg, &at, shown) {
                    Err(refusal) => return *refusal,
                    Ok(live) => live,
                };
                if was.as_ref() != Some(&live)
                    || !crate::prelogin::one_shared_switch(&live, &options)
                {
                    return Self::state_changed();
                }
                if let Some((scope, mut saved)) = stored.filter(|_| !uac_meant) {
                    let owner = shared_host_owner(scope, &saved);
                    if let Some(denial) = shared_edit_conflict(caller, owner) {
                        return denial;
                    }
                    // A stop can still be owed after an unreadable config or
                    // recorded only by the device reset mark, even after restart.
                    if saved.enabled
                        && !cfg.enabled
                        && (self.keep_off.load(Ordering::Acquire)
                            || self.store.device_reset_pending().unwrap_or(false))
                    {
                        saved.enabled = false;
                    }
                    // The token describes the locked cache. Never save it over
                    // a different account's metadata or newer options on disk.
                    if saved != *cfg {
                        return Self::state_changed();
                    }
                }
                live.allow_uac_control
            } else {
                self.uac_in_force(&cfg)
            };
            let (write_scope, keep_enabled) = if shown.is_some() && !uac_meant {
                // The checked diff above names exactly one clipboard or display
                // switch. Keep the host's owner without elevating the caller.
                (SettingsScope::Admin, preserved.is_some())
            } else {
                if let Some(denial) = Self::host_claim_conflict(&self.store, caller, preserved) {
                    return denial;
                }
                let Some(scope) = resolve_options_write_scope(caller, preserved) else {
                    return scope_conflict(preserved);
                };
                scope
            };
            let before = ServiceHostOptions {
                allow_uac_control: prev_policy,
                ..cfg.options.clone()
            };
            let options = apply_change(&before, was.as_ref(), &options);
            let mut next = cfg.clone();
            if !keep_enabled {
                next.enabled = false;
            }
            next.options = options.clone();
            if uac_meant {
                note_uac_choice(&mut next, prev_policy);
            }
            // Such a request passes without an unlock, so it must not leave a trace.
            if next == *cfg && (!sync_policy || options.allow_uac_control == prev_policy) {
                drop(cfg);
                return self.sync_security(
                    WorkerCommand::update_options(options),
                    "host options unchanged",
                );
            }
            crate::caller::changes_access(access_change(&before, &options));
            // The policy goes first: whatever fails then, the file never keeps options that
            // a worker would take from it although they were refused.
            let new_policy = sync_policy && options.allow_uac_control != prev_policy;
            // UAC control is in force at once, the rest only once the worker has it. So what
            // the change takes away is taken away before, as a change of its own. It stays
            // away if the other one fails.
            let both = options_both_allow(&before, &options);
            let less = both != before || next.enabled != cfg.enabled;
            if new_policy && options.allow_uac_control && less {
                let first = HostConfig {
                    enabled: next.enabled,
                    options: both.clone(),
                    ..cfg.clone()
                };
                if let Err(error) = save(write_scope, &first) {
                    return not_stored("failed to persist host options", &error, true);
                }
                *cfg = first;
                drop(cfg);
                let reply = stored(both);
                if !matches!(reply, Response::Ack { ok: true, .. }) {
                    return reply;
                }
                // The rest gives access, so somebody still has to wait for it.
                crate::caller::turn_came();
                if crate::caller::still_asked().is_err() {
                    return change_failed("nobody waits for the host options", true);
                }
                cfg = self.config();
            }
            if new_policy && write_policy(options.allow_uac_control).is_err() {
                return change_failed("failed to update UAC control policy", true);
            }
            if let Err(error) = save(write_scope, &next) {
                let back = !new_policy || write_policy(prev_policy).is_ok();
                return not_stored("failed to persist host options", &error, back);
            }
            *cfg = next;
            options
        };
        stored(options)
    }

    pub fn set_allow_hevc(&self, enabled: bool) -> Response {
        self.set_permission(HostPermission::Hevc(enabled))
    }

    pub fn set_allow_host_curtain(&self, enabled: bool) -> Response {
        self.set_permission(HostPermission::Curtain(enabled))
    }

    pub(crate) fn set_auto_lock_on_disconnect(&self, enabled: bool) -> Response {
        self.update_and_snapshot(HostPermission::AutoLock(enabled))
    }

    pub(crate) fn set_allow_ghost_pointer(&self, enabled: bool) -> Response {
        self.update_and_snapshot(HostPermission::GhostPointer(enabled))
    }

    pub(crate) fn set_host_disarm_at(&self, deadline: Option<u64>) -> Response {
        self.update_and_snapshot(HostPermission::DisarmAt(deadline))
    }

    fn update_and_snapshot(&self, permission: HostPermission) -> Response {
        match self.set_permission(permission) {
            saved @ Response::Ack { ok: true, .. } => {
                if matches!(permission, HostPermission::DisarmAt(_)) {
                    self.check_disarm(now_unix());
                    self.wake();
                }
                match self.get_host_snapshot() {
                    // It is saved, even if the other settings cannot be read now.
                    Response::Error { .. } => saved,
                    snapshot => snapshot,
                }
            }
            other => other,
        }
    }

    fn set_permission(&self, permission: HostPermission) -> Response {
        self.set_permission_with(
            permission,
            || self.store.write_scope(),
            || self.store.scoped_config(),
            |scope, cfg| self.store.save_config_in_scope(scope, cfg),
        )
    }

    // The active console may change only the named permission, including
    // when pre-login access placed the rest of the configuration under Admin.
    fn set_permission_with(
        &self,
        permission: HostPermission,
        read_caller: impl FnOnce() -> Result<SettingsScope, ServiceError>,
        read_config: impl FnOnce() -> Result<Option<(SettingsScope, HostConfig)>, ServiceError>,
        save_config: impl FnOnce(SettingsScope, &HostConfig) -> Result<(), ServiceError>,
    ) -> Response {
        let _guard = self.lifecycle();
        let updated_options = {
            let mut cfg = self.config();
            let caller = match read_caller() {
                Ok(scope)
                    if matches!(
                        scope,
                        SettingsScope::Admin | SettingsScope::Console(_) | SettingsScope::LocalUser
                    ) =>
                {
                    scope
                }
                _ => {
                    return Response::Error {
                        code: ErrorCode::Unauthorized,
                        message: "unauthorized to modify host options".into(),
                    };
                }
            };
            let stored = match read_config() {
                Ok(v) if self.config_is_read(&cfg) => v,
                _ => return Self::config_error(&self.store),
            };
            let (write_scope, mut next) = match stored {
                Some((owner @ SettingsScope::Console(_), _))
                    if matches!(caller, SettingsScope::Console(_)) && caller != owner =>
                {
                    return scope_conflict(Some(owner));
                }
                Some((
                    scope @ (SettingsScope::Admin
                    | SettingsScope::Console(_)
                    | SettingsScope::LocalUser),
                    stored_cfg,
                )) => {
                    // On a console-owned host lent to pre-login access (`Admin` scope
                    // with `pre_login_origin: Console(owner)`), only the owning console
                    // account or an administrator may change any host permission toggle
                    // (`Curtain`, `Hevc`, `GhostPointer`, `AutoLock`, `DisarmAt`).
                    // Shared Admin hosts (`pre_login_origin: None | Some(Admin)`) remain
                    // operable by any active console user for these scoped toggles.
                    if let Some(denial) =
                        shared_edit_conflict(caller, shared_host_owner(scope, &stored_cfg))
                    {
                        return denial;
                    }
                    (scope, stored_cfg)
                }
                _ => {
                    let owner = match Self::initial_option_owner(&self.store, caller) {
                        Ok(owner) => owner,
                        Err(denial) => return *denial,
                    };
                    let mut fresh = cfg.clone();
                    fresh.enabled = false;
                    (owner, fresh)
                }
            };
            // Hosting can be off here while the file still says on, if storing "off"
            // failed. Another setting must never turn it back on.
            next.enabled &= cfg.enabled;
            let before = next.options.clone();
            match permission {
                HostPermission::Hevc(enabled) => next.options.allow_hevc = enabled,
                HostPermission::Curtain(enabled) => next.options.allow_host_curtain = enabled,
                HostPermission::AutoLock(enabled) => next.options.auto_lock_on_disconnect = enabled,
                HostPermission::DisarmAt(deadline) => next.options.host_disarm_at_unix = deadline,
                HostPermission::GhostPointer(enabled) => next.options.allow_ghost_pointer = enabled,
            }
            crate::caller::changes_access(access_change(&before, &next.options));
            if let Err(error) = save_config(write_scope, &next) {
                return not_stored("failed to persist host options", &error, true);
            }
            let opts = next.options.clone();
            *cfg = next;
            opts
        };
        let (event, enabled) = match permission {
            HostPermission::Hevc(on) => ("hevcChanged", on),
            HostPermission::Curtain(on) => ("curtainChanged", on),
            HostPermission::AutoLock(on) => ("autoLockChanged", on),
            HostPermission::DisarmAt(at) => ("disarmTimerChanged", at.is_some()),
            HostPermission::GhostPointer(on) => ("ghostPointerChanged", on),
        };
        self.store.audit(
            Access,
            event,
            None,
            if enabled { "enabled" } else { "disabled" },
        );
        self.sync_security(
            WorkerCommand::UpdateOptions {
                options: updated_options,
                retry_hevc: matches!(permission, HostPermission::Hevc(true)),
            },
            match permission {
                HostPermission::Hevc(_) => "HEVC option updated",
                HostPermission::Curtain(_) => "host curtain option updated",
                _ => "host options updated",
            },
        )
    }

    // Checked under transition and lifecycle before changing the policy or
    // promoting credentials. Older callers do not send the state they saw.
    fn pre_login_options(
        &self,
        asked: Asked,
        transition: &HostTransition,
        stored: Option<&(SettingsScope, HostConfig)>,
        active: Option<SettingsScope>,
        now: u64,
    ) -> Result<ServiceHostOptions, Box<Response>> {
        let at = StateAt {
            owner: Some(stored.map(|(scope, _)| *scope)),
            active,
            now,
        };
        let cfg = self.config();
        self.options_as_shown(&cfg, &at, asked.shown)?;
        if self.ended_since(asked, transition) {
            return Err(Box::new(Self::superseded()));
        }
        // Only drop timers that were already over when the request arrived.
        // The supervisor need not have seen the deadline yet.
        let mut options = match stored {
            Some((scope, saved)) => options_to_start(saved, Some(*scope), active, asked.at),
            None => store::default_host_options(),
        };
        if !cfg.enabled {
            if [cfg.options.host_disarm_at_unix, options.host_disarm_at_unix]
                .into_iter()
                .flatten()
                .any(|deadline| asked.at < deadline && deadline <= now)
            {
                return Err(Box::new(Self::superseded()));
            }
            // A failed stop may have left "on" in the saved configuration.
            options.host_disarm_at_unix.take_if(|at| *at <= asked.at);
        }
        Ok(options)
    }

    pub(crate) fn set_pre_login_access(&self, switch: impl Into<Switch>) -> Response {
        let sync_policy = self.store.is_system_store() && is_running_as_system();
        self.set_pre_login_access_with(
            switch,
            || self.store.write_scope(),
            || self.store.scoped_config(),
            || self.store.scoped_pin(),
            SettingsScope::active_console,
            |scope, pin| self.store.save_pin_in_scope(scope, pin),
            |scope, cfg| self.store.save_config_in_scope(scope, cfg),
            sync_policy,
            || self.allow_uac_control(),
            store::set_uac_control_policy,
            || {
                if is_running_as_system() && current_session() == Some(0) {
                    verify_tailscale_ready().map(Some)
                } else {
                    Ok(None)
                }
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn set_pre_login_access_with(
        &self,
        switch: impl Into<Switch>,
        read_caller: impl FnOnce() -> Result<SettingsScope, ServiceError>,
        read_config: impl FnOnce() -> Result<Option<(SettingsScope, HostConfig)>, ServiceError>,
        read_pin: impl FnOnce() -> Result<Option<(SettingsScope, PinCredential)>, ServiceError>,
        active_console: impl FnOnce() -> Option<SettingsScope>,
        mut save_pin: impl FnMut(SettingsScope, &PinCredential) -> Result<(), ServiceError>,
        mut save_config: impl FnMut(SettingsScope, &HostConfig) -> Result<(), ServiceError>,
        sync_policy: bool,
        read_uac_policy: impl FnOnce() -> bool,
        mut write_uac_policy: impl FnMut(bool) -> Result<(), ServiceError>,
        probe_tailscale: impl FnOnce() -> Result<Option<(String, Ipv4Addr)>, ServiceError>,
    ) -> Response {
        let switch = switch.into();
        let asked = self.asked(switch);
        let caller = match read_caller() {
            Ok(SettingsScope::Admin) => SettingsScope::Admin,
            Ok(SettingsScope::LocalUser) if !self.store.is_system_store() => {
                SettingsScope::LocalUser
            }
            _ => {
                return Response::Error {
                    code: ErrorCode::Unauthorized,
                    message: "administrator elevation required for pre-login access".into(),
                };
            }
        };

        let Switch {
            on: enabled, shown, ..
        } = switch;
        if enabled {
            let at = self.state_now();
            if let Err(error) = self.options_as_shown(&self.config(), &at, shown) {
                return *error;
            }
        }
        // Ensure host TLS identity is prepared when enabling and Tailscale is ready.
        if enabled {
            if let Ok(Some((host_name, ip))) = probe_tailscale() {
                if self.store.load_or_create_identity(&host_name, ip).is_err() {
                    return Response::Error {
                        code: ErrorCode::Internal,
                        message: "failed to prepare host key".into(),
                    };
                }
            }
        }

        // Disabling can also stop hosting, so match disable's lock order.
        let mut transition = self.transition.lock().unwrap_or_else(|e| e.into_inner());
        let mut backoff = self.lifecycle();
        let active = active_console();
        let stored_cfg = match read_config() {
            Ok(v) if self.config_is_read(&self.config()) => v,
            _ => return Self::config_error(&self.store),
        };
        let stored_pin = match read_pin() {
            Ok(v) => v,
            Err(_) => {
                return Response::Error {
                    code: ErrorCode::Internal,
                    message: "failed to read unattended PIN configuration".into(),
                };
            }
        };
        let uac_before = read_uac_policy();

        if enabled {
            // Only promote an existing Admin PIN or the active console user's PIN.
            // Never promote a different user's Console PIN to machine-wide Admin scope.
            let Some((orig_pin_scope, pin_cred)) = stored_pin.filter(|(scope, _)| match scope {
                SettingsScope::Admin | SettingsScope::LocalUser => true,
                SettingsScope::Console(_) => active == Some(*scope),
                SettingsScope::Unbound => false,
            }) else {
                return Response::Error {
                    code: ErrorCode::Unauthorized,
                    message: PRELOGIN_PIN_REQUIRED_MSG.into(),
                };
            };
            // This turns hosting on as well. The account whose PIN and options are taken has
            // to be the one that the check is about.
            let mut options = match self.pre_login_options(
                asked,
                &transition,
                stored_cfg.as_ref(),
                active,
                now_unix(),
            ) {
                Ok(options) => options,
                Err(error) => return *error,
            };
            if !self.finish_pending_reset(&mut transition) {
                return Self::device_error();
            }

            let target_scope = if self.store.is_system_store() {
                SettingsScope::Admin
            } else {
                caller
            };

            let (pre_login_origin, pre_login_prev_uac) = match &stored_cfg {
                Some((SettingsScope::Admin, cfg)) if cfg.pre_login_access_enabled => {
                    // R3: Keep existing origin only when the PIN being used is still Admin
                    // or matches that exact console origin; otherwise sever to None.
                    let kept_origin = match (orig_pin_scope, cfg.pre_login_origin) {
                        (SettingsScope::Admin, origin) => origin,
                        (
                            SettingsScope::Console(pin_hash),
                            Some(PreLoginOrigin::Console(orig_hash)),
                        ) if pin_hash == orig_hash => Some(PreLoginOrigin::Console(orig_hash)),
                        _ => None,
                    };
                    (kept_origin, cfg.pre_login_prev_uac)
                }
                Some((SettingsScope::LocalUser, cfg))
                    if !self.store.is_system_store() && cfg.pre_login_access_enabled =>
                {
                    (cfg.pre_login_origin, cfg.pre_login_prev_uac)
                }
                Some((SettingsScope::Console(hash), _))
                    if active == Some(SettingsScope::Console(*hash))
                        && orig_pin_scope == SettingsScope::Console(*hash) =>
                {
                    (Some(PreLoginOrigin::Console(*hash)), Some(uac_before))
                }
                None if matches!(orig_pin_scope, SettingsScope::Console(hash) if active == Some(SettingsScope::Console(hash))) =>
                {
                    let SettingsScope::Console(hash) = orig_pin_scope else {
                        unreachable!()
                    };
                    (Some(PreLoginOrigin::Console(hash)), Some(uac_before))
                }
                _ => (Some(PreLoginOrigin::Admin), Some(uac_before)),
            };
            options.allow_uac_control = true;

            let next_cfg = HostConfig {
                enabled: true,
                pre_login_access_enabled: true,
                pre_login_origin,
                pre_login_prev_uac,
                options: options.clone(),
            };

            let mut uac_mutated = false;
            if sync_policy && !uac_before {
                if write_uac_policy(true).is_err() {
                    return Response::Error {
                        code: ErrorCode::Internal,
                        message: "failed to enable UAC control policy".into(),
                    };
                }
                uac_mutated = true;
            }
            // The sign-in screen has no account, so the OTP moves with the PIN. It must
            // come from the account that the PIN came from.
            let pin_owner = match pre_login_origin {
                Some(PreLoginOrigin::Console(id)) => SettingsScope::Console(id),
                _ => orig_pin_scope,
            };
            let key_owner = active.filter(|scope| *scope == pin_owner);
            let key_promoted = match self.store.promote_totp_owner(key_owner) {
                Ok(promoted) => promoted,
                Err(err) => {
                    let back = !uac_mutated || write_uac_policy(uac_before).is_ok();
                    return match err {
                        ServiceError::AccessDenied(message) if back => Response::Error {
                            code: ErrorCode::Unauthorized,
                            message,
                        },
                        _ => change_failed(
                            "failed to promote the authenticator to admin scope",
                            back,
                        ),
                    };
                }
            };
            let undo_key = || !key_promoted || self.store.demote_totp_owner().is_ok();
            if let Err(error) = save_pin(target_scope, &pin_cred) {
                let mut back = undo_key();
                back &= !uac_mutated || write_uac_policy(uac_before).is_ok();
                return not_stored(
                    "failed to promote unattended PIN to admin scope",
                    &error,
                    back,
                );
            }
            if let Err(error) = save_config(target_scope, &next_cfg) {
                let mut back = save_pin(orig_pin_scope, &pin_cred).is_ok();
                back &= undo_key();
                back &= !uac_mutated || write_uac_policy(uac_before).is_ok();
                return not_stored(
                    "failed to persist pre-login host configuration",
                    &error,
                    back,
                );
            }

            {
                let mut cfg = self.config();
                if !cfg.enabled {
                    *backoff = WorkerBackoff::default();
                }
                *cfg = next_cfg;
            }
            self.confirm_enabled.store(false, Ordering::Release);
            self.invalidate_tailscale_unattended_cache();
            self.store.audit(Access, "preLoginChanged", None, "enabled");
            self.request_listener_wake();

            let pin_sync = self.sync_security(WorkerCommand::ReloadPin, "pre-login access enabled");
            if matches!(pin_sync, Response::Error { .. }) {
                return pin_sync;
            }
            return self.sync_security(
                WorkerCommand::update_options(options),
                "pre-login access enabled",
            );
        }

        // Disable pre-login access safely & idempotently:
        // Only act when pre-login is actually enabled under the active scope
        // (Admin on system store, LocalUser on non-system test store). Never overwrite
        // Console/Unbound/already-disabled stores or transfer ownership to a different user.
        // The caller check above already pairs each scope with its store.
        let Some((_, current_cfg)) = stored_cfg
            .as_ref()
            .filter(|(scope, cfg)| *scope == caller && cfg.pre_login_access_enabled)
        else {
            // An earlier try may have turned it off without giving the key back.
            if let Err(failure) = self.give_key_back() {
                return *failure;
            }
            self.invalidate_tailscale_unattended_cache();
            return Response::Ack {
                ok: true,
                detail: "pre-login access already disabled".into(),
            };
        };

        // R1: Disabling pre-login MUST NEVER re-enable UAC control if an admin explicitly
        // turned UAC control off after enabling pre-login.
        let restored_uac = uac_before
            && current_cfg
                .pre_login_prev_uac
                .unwrap_or(current_cfg.options.allow_uac_control);
        let mut next_cfg = current_cfg.clone();
        // As in set_permission_with: never turn hosting back on.
        next_cfg.enabled &= self.is_enabled();
        next_cfg.pre_login_access_enabled = false;
        next_cfg.pre_login_origin = None;
        next_cfg.pre_login_prev_uac = None;
        next_cfg.options.allow_uac_control = restored_uac;

        let (target_scope, demote_pin_to) = if caller == SettingsScope::Admin {
            match current_cfg.pre_login_origin {
                // Only demote back to the EXACT original console user when that user is active.
                Some(PreLoginOrigin::Console(orig_hash))
                    if active == Some(SettingsScope::Console(orig_hash)) =>
                {
                    let orig_scope = SettingsScope::Console(orig_hash);
                    let demote = stored_pin
                        .as_ref()
                        .filter(|(scope, _)| *scope == SettingsScope::Admin)
                        .map(|(_, pin)| (orig_scope, pin.clone()));
                    (orig_scope, demote)
                }
                // Originally Admin-owned: stay Admin with pre-login enforcement disabled.
                Some(PreLoginOrigin::Admin) => (SettingsScope::Admin, None),
                // Origin mismatch (different user B, active == None, or PIN changed by Admin):
                // keep Admin scope, stop hosting, and NEVER transfer config/PIN to another user.
                Some(PreLoginOrigin::Console(_)) | None => {
                    next_cfg.enabled = false;
                    (SettingsScope::Admin, None)
                }
            }
        } else {
            (SettingsScope::LocalUser, None)
        };

        let mut uac_mutated = false;
        if sync_policy && restored_uac != uac_before {
            if write_uac_policy(restored_uac).is_err() {
                return Response::Error {
                    code: ErrorCode::Internal,
                    message: "failed to restore UAC control policy".into(),
                };
            }
            uac_mutated = true;
        }
        let key_owner = match self.give_key_back() {
            Ok(owner) => owner,
            Err(failure) => {
                if uac_mutated && write_uac_policy(uac_before).is_err() {
                    return change_failed("failed to give the authenticator back", false);
                }
                return *failure;
            }
        };
        let undo_key = || key_owner.is_none() || self.store.promote_totp_owner(key_owner).is_ok();
        if let Some((pin_scope, ref pin_cred)) = demote_pin_to {
            if let Err(error) = save_pin(pin_scope, pin_cred) {
                let mut back = undo_key();
                back &= !uac_mutated || write_uac_policy(uac_before).is_ok();
                return not_stored("failed to demote unattended PIN scope", &error, back);
            }
        }
        if let Err(error) = save_config(target_scope, &next_cfg) {
            let mut back = true;
            if let Some((orig_scope, ref orig_pin)) = stored_pin {
                if demote_pin_to.is_some() {
                    back = save_pin(orig_scope, orig_pin).is_ok();
                }
            }
            back &= undo_key();
            back &= !uac_mutated || write_uac_policy(uac_before).is_ok();
            return not_stored("failed to persist host configuration", &error, back);
        }

        let keep_enabled = next_cfg.enabled;
        let next_options = next_cfg.options.clone();
        let was_enabled = {
            let mut cfg = self.config();
            let was_enabled = cfg.enabled || current_cfg.enabled;
            *cfg = next_cfg;
            was_enabled
        };
        self.invalidate_tailscale_unattended_cache();
        self.store
            .audit(Access, "preLoginChanged", None, "disabled");
        if !keep_enabled {
            *self.pending_disarm() = None;
            self.confirm_enabled.store(false, Ordering::Release);
            // A host that was already off has its own audit entry.
            let event = was_enabled.then_some("hostDisabled");
            self.finish_disable_locked(&mut transition, true, event);
            self.wake();
            if transition.pending_reset {
                return Self::device_error();
            }
            return Response::Ack {
                ok: true,
                detail: "pre-login access disabled".into(),
            };
        }
        let pin_sync = self.sync_security(WorkerCommand::ReloadPin, "pre-login access disabled");
        if matches!(pin_sync, Response::Error { .. }) {
            return pin_sync;
        }
        self.sync_security(
            WorkerCommand::update_options(next_options),
            "pre-login access disabled",
        )
    }
}

/// `change_failed` for a file that could not be saved. The app knows the reason if another
/// program has it open.
fn not_stored(message: &str, error: &ServiceError, back: bool) -> Response {
    match error {
        ServiceError::Win32(reason) | ServiceError::NotNow(reason)
            if back && reason == store::STORED_FILE_IN_USE =>
        {
            change_failed(&error.to_string(), back)
        }
        _ => change_failed(message, back),
    }
}

/// The answer for a change that failed half way. `back`: what was stored of it is undone.
fn change_failed(message: &str, back: bool) -> Response {
    let mut message = message.to_owned();
    if !back {
        tracing::error!("a change failed, and the settings from before could not be restored");
        message += "; the settings from before could not be restored";
    }
    Response::Error {
        code: ErrorCode::Internal,
        message,
    }
}

/// Who may replace or remove the unattended PIN: its owner and administrators.
/// A PIN set or promoted by an administrator guards the whole PC.
fn pin_owner_conflict(
    caller: Option<SettingsScope>,
    owner: Result<Option<SettingsScope>, ServiceError>,
) -> Option<Response> {
    match (caller, owner) {
        // It is whole, and nobody knows whose it is.
        (_, Err(err)) if err.is_not_now() => Some(pin_unread()),
        // They may also replace a PIN that is damaged.
        (Some(SettingsScope::Admin | SettingsScope::LocalUser), _) => None,
        (Some(_), Ok(None)) => None,
        (Some(caller), Ok(Some(owner))) if caller == owner => None,
        (_, Ok(owner)) => Some(scope_conflict(owner)),
        (_, Err(_)) => Some(pin_unread()),
    }
}

/// What a read of the PIN found.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PinNow {
    Missing,
    Good,
    Damaged,
    /// The file or Windows was busy.
    Unread,
}

fn pin_unread() -> Response {
    Response::Error {
        code: ErrorCode::Internal,
        message: "failed to read unattended PIN configuration".into(),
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

/// The options of `owner` stay only for the active console user and for an administrator.
/// Another account never inherits them.
fn options_to_start(
    cfg: &HostConfig,
    owner: Option<SettingsScope>,
    active: Option<SettingsScope>,
    now: u64,
) -> ServiceHostOptions {
    let mut options = match owner {
        Some(scope @ SettingsScope::Console(_)) if active != Some(scope) => {
            store::default_host_options()
        }
        Some(SettingsScope::Unbound) => store::default_host_options(),
        _ => cfg.options.clone(),
    };
    // A timer that ran out earlier must not end what starts now.
    if !cfg.enabled {
        options.host_disarm_at_unix.take_if(|at| *at <= now);
    }
    options
}

/// Tags and checked clipboard/display switches are shared on a machine host.
/// Lending a console host to pre-login access changes storage, not ownership.
/// Recovery turns access off before it can give the host back to that account.
fn shared_host_owner(scope: SettingsScope, cfg: &HostConfig) -> SettingsScope {
    match (scope, cfg.pre_login_origin) {
        (SettingsScope::Admin, Some(PreLoginOrigin::Console(id))) => SettingsScope::Console(id),
        _ => scope,
    }
}

fn shared_edit_conflict(caller: SettingsScope, owner: SettingsScope) -> Option<Response> {
    (matches!(owner, SettingsScope::Console(_))
        && caller != owner
        && caller != SettingsScope::Admin)
        .then(|| scope_conflict(Some(owner)))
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
    fn growth_logoff_is_single_use_and_only_a_real_logon_rearms_the_session() {
        let at = Instant::now();
        let mut logoffs = ConsoleLogoffs::default();
        for event in [0, 1, 2, 3, 4, 7, 8] {
            assert!(!logoffs.observe(event, 3, at, 1));
        }
        assert!(logoffs.pending.is_none());
        assert!(logoffs.observe(WTS_SESSION_LOGOFF, 3, at, 2));
        let first = logoffs.pending.take().unwrap();
        assert!(!logoffs.observe(WTS_SESSION_LOGOFF, 3, at + LOGOFF_WINDOW, 3));
        assert!(logoffs.pending.is_none());
        assert!(logoffs.route(first).is_none());
        assert!(first.fresh(at));
        assert!(!first.fresh(at + LOGOFF_WINDOW));
        assert!(!first.fresh(at - Duration::from_millis(1)));
        assert!(!logoffs.observe(WTS_SESSION_LOGON, 3, at, 4));
        assert!(logoffs.active_epoch.is_none());
        assert!(logoffs.observe(WTS_SESSION_LOGOFF, 3, at + LOGOFF_WINDOW, 5));
        assert_eq!(logoffs.pending.take().unwrap().epoch, 5);
    }

    #[test]
    fn growth_logoff_survives_physical_detach_before_or_after_the_notice() {
        use VacancyCheck::*;
        let at = Instant::now();
        for events in [
            [(2, 3), (6, 3), (1, 4)],
            [(6, 3), (2, 3), (1, 4)],
            [(2, 3), (1, 4), (6, 3)],
        ] {
            let mut logoffs = ConsoleLogoffs::default();
            let mut notice = None;
            for (index, (event, session)) in events.into_iter().enumerate() {
                if logoffs.observe(event, session, at, index as u64 + 1) {
                    notice = logoffs.pending.take();
                }
            }
            let notice = notice.unwrap();
            assert_eq!(notice.session, 3);
            let path = logoffs.route(notice).unwrap();
            let mut vacancy = ConsoleVacancy::default();
            let mut sample = |id| vacancy.sample(3, path, id, |_| Some(false));
            assert_eq!(sample(u32::MAX), Wait);
            assert_eq!(sample(4), Wait);
            assert_eq!(sample(u32::MAX), Wait);
            assert_eq!(sample(4), Wait);
            assert_eq!(sample(4), Vacant);
            assert_eq!(sample(4), Vacant);
            assert_eq!(sample(5), Abort);
        }
    }

    #[test]
    fn growth_logoff_requires_a_new_vacancy_after_handover_and_rejects_a_user() {
        use VacancyCheck::*;
        let at = Instant::now();
        let mut logoffs = ConsoleLogoffs::default();
        assert!(logoffs.observe(WTS_SESSION_LOGOFF, 3, at, 1));
        let notice = logoffs.pending.take().unwrap();
        let mut vacancy = ConsoleVacancy::default();
        let path = logoffs.route(notice).unwrap();
        assert_eq!(vacancy.sample(3, path, 3, |_| Some(true)), Wait);
        assert_eq!(vacancy.sample(3, path, 3, |_| Some(false)), Wait);
        assert_eq!(vacancy.sample(3, path, 3, |_| Some(false)), Vacant);
        let mut returned = vacancy;
        assert_eq!(returned.sample(3, path, 3, |_| Some(true)), Abort);
        logoffs.observe(WTS_CONSOLE_DISCONNECT, 3, at, 2);
        let detached = logoffs.route(notice).unwrap();
        assert_eq!(vacancy.sample(3, detached, 3, |_| panic!()), Wait);
        logoffs.observe(WTS_CONSOLE_CONNECT, 4, at, 3);
        let next = logoffs.route(notice).unwrap();
        let mut unrelated = vacancy;
        assert_eq!(unrelated.sample(3, next, 5, |_| panic!()), Abort);
        assert_eq!(vacancy.sample(3, next, 4, |_| None), Wait);
        let mut switched = vacancy;
        assert_eq!(switched.sample(3, next, 4, |_| Some(true)), Abort);
        assert_eq!(vacancy.sample(3, next, 4, |_| Some(false)), Wait);
        assert_eq!(vacancy.sample(3, next, 4, |_| Some(false)), Vacant);
    }

    #[test]
    fn growth_logoff_rejects_other_events_skipped_epochs_and_repeated_switches() {
        let at = Instant::now();
        for (event, id, epoch) in [
            (2, 9, 2),
            (1, 4, 3),
            (3, 3, 2),
            (5, 9, 2),
            (7, 3, 2),
            (8, 3, 2),
        ] {
            let mut logoffs = ConsoleLogoffs::default();
            logoffs.observe(WTS_SESSION_LOGOFF, 3, at, 1);
            let notice = logoffs.pending.take().unwrap();
            logoffs.observe(event, id, at, epoch);
            assert!(logoffs.route(notice).is_none());
        }
        let mut logoffs = ConsoleLogoffs::default();
        logoffs.observe(WTS_SESSION_LOGOFF, 3, at, 1);
        let notice = logoffs.pending.take().unwrap();
        logoffs.observe(WTS_CONSOLE_CONNECT, 4, at, 2);
        logoffs.observe(WTS_CONSOLE_CONNECT, 5, at, 3);
        assert!(logoffs.route(notice).is_none());
    }

    #[test]
    fn growth_logoff_replaces_queued_work_and_cancels_on_suspend_or_host_change() {
        let at = Instant::now();
        let (dir, manager) = temp_manager("logoff");
        assert!(manager.logoffs().observe(WTS_SESSION_LOGOFF, 3, at, 1));
        assert!(manager.logoffs().observe(WTS_SESSION_LOGOFF, 4, at, 2));
        let latest = manager.logoffs().pending.take().unwrap();
        assert_eq!(latest.session, 4);
        assert_eq!(manager.logoffs().active_epoch, Some(latest.epoch));
        manager.logoffs().cancel();
        assert!(manager.logoffs().active_epoch.is_none());
        assert!(!manager.logoffs().observe(WTS_SESSION_LOGOFF, 4, at, 3));
        assert!(manager.logoffs().observe(WTS_SESSION_LOGOFF, 5, at, 4));
        manager.advance_generation(&mut manager.transition.lock().unwrap());
        assert!(manager.logoffs().pending.is_none());
        assert!(manager.logoffs().active_epoch.is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn growth_logoff_runs_during_worker_waits_and_keeps_only_the_latest_notice() {
        let (dir, manager) = temp_manager("logoff-busy");
        manager.config().enabled = true;
        let stop = AtomicBool::new(false);
        let wait = Duration::from_secs(2);
        let (seen, arrivals) = std::sync::mpsc::channel();
        let (release, resume) = std::sync::mpsc::channel();
        let publish = |id| {
            manager.record_console_event(WTS_SESSION_LOGOFF, id, Instant::now(), u64::from(id));
        };

        // Even a notice that beats thread startup must be consumed. Keep both
        // worker locks until the observer has handled a second, newer logoff.
        publish(3);
        manager.with_logoff_observer(
            &stop,
            move |notice| {
                seen.send(notice.session).unwrap();
                resume.recv_timeout(wait).unwrap();
            },
            || {
                let _launch = manager.lifecycle.lock().unwrap();
                let _exchange = manager.worker.lock().unwrap();
                assert_eq!(arrivals.recv_timeout(wait).unwrap(), 3);
                publish(4);
                publish(5);
                release.send(()).unwrap();
                assert_eq!(arrivals.recv_timeout(wait).unwrap(), 5);
                publish(6);
                stop.store(true, Ordering::Release);
                release.send(()).unwrap();
            },
        );
        assert!(arrivals.try_recv().is_err());
        assert!(manager.logoffs().pending.is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn growth_logoff_monitor_closes_on_early_supervisor_exit() {
        let (dir, manager) = temp_manager("logoff-exit");
        let stop = AtomicBool::new(false);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            manager.with_logoff_observer(&stop, |_| unreachable!(), || panic!("supervisor"));
        }));
        assert!(result.is_err());
        manager.record_console_event(WTS_SESSION_LOGOFF, 3, Instant::now(), 1);
        assert!(manager.logoffs().pending.is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn setup_checks_generated_and_imported_secrets_before_replacing_credentials() {
        use crate::requests::dispatch_with_manager;
        use tailnet_desk_protocol::{ServiceIpcRequest as Request, UnattendedAuthMode::*};
        let (dir, manager) = temp_manager("setup");
        let request = |req| dispatch_with_manager(&req, Some(&manager));
        assert!(request(Request::SetUnattendedAuthMode { mode: TotpOnly }).is_err());
        assert!(request(Request::SetUnattendedAuthMode { mode: PinAndTotp }).is_err());
        let Response::TotpSetupChallenge {
            secret_base32,
            otpauth_uri,
            qr_svg,
        } = request(Request::StartTotpSetup {
            host_label: "Office / 업무용 PC".into(),
        })
        .unwrap()
        else {
            panic!("missing enrollment challenge")
        };
        assert_eq!(secret_base32.len(), 32);
        assert!(otpauth_uri.contains(&format!("?secret={secret_base32}&issuer=TailnetDesk")));
        assert_eq!(qr_svg, *HostStore::qr_svg(&otpauth_uri).unwrap());
        assert!(!dir.join("totp-otc.bin").exists());
        assert!(
            matches!(request(Request::GetTotpStatus).unwrap(), Response::TotpStatusResponse {
            status
        } if !status.configured && status.mode == PinOnly)
        );
        let imported = " gezd-gnbv gy3t-qojq gezd gnbv gy3t qojq ";
        assert!(HostStore::verify_totp_candidate(imported, "287082", 59));
        assert!(!HostStore::verify_totp_candidate(imported, "287082", 119));
        assert!(!HostStore::verify_totp_candidate(imported, "28708", 59));
        for secret in [&secret_base32[..], imported] {
            let code = crate::store::totp_otc::test_totp_code(secret, now_unix());
            let code = std::str::from_utf8(&*code).unwrap();
            let confirmed = request(Request::ConfirmTotpSetup {
                secret_base32: secret.to_string(),
                code: code.into(),
                mode: TotpOnly,
            })
            .unwrap();
            assert!(matches!(confirmed, Response::TotpStatusResponse { status }
                if status.mode == TotpOnly && status.configured));
            assert!(!manager.store.verify_totp(code, now_unix()));
            let before = std::fs::read(dir.join("totp-otc.bin")).unwrap();
            let _ = request(Request::StartTotpSetup {
                host_label: "Other".into(),
            })
            .unwrap();
            assert!(request(Request::ConfirmTotpSetup {
                secret_base32: secret.into(),
                code: "not-an-otp".into(),
                mode: PinOnly,
            })
            .is_err());
            assert_eq!(std::fs::read(dir.join("totp-otc.bin")).unwrap(), before);
            let events = serde_json::to_string(&request(Request::GetSecurityLog).unwrap()).unwrap();
            assert!(!events.contains(secret));
            assert!(!events.contains(&format!("\"{code}\"")));
        }
        assert!(matches!(
            request(Request::SetUnattendedAuthMode { mode: PinAndTotp }).unwrap(),
            Response::TotpStatusResponse { status } if status.configured && status.mode == PinAndTotp
        ));
        assert!(matches!(
            manager.get_host_snapshot(),
            Response::HostSnapshot { totp_status: Some(status), .. } if status.mode == PinAndTotp
        ));
        assert!(matches!(
            request(Request::DisableTotp).unwrap(),
            Response::TotpStatusResponse { status } if !status.configured && status.mode == PinOnly
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_its_owner_or_an_administrator_may_replace_or_remove_the_pin() {
        let (dir, manager) = temp_manager("pin-owner");
        let (alice, bob) = (Console([1; 32]), Console([2; 32]));
        let console = store::simulated::Service::start(Some(alice));
        let set = |scope: SettingsScope, pin: Option<&str>| {
            scope.with_request(|| manager.set_unattended_pin(pin.is_some(), pin))
        };
        let refused = |response, reason: &str| {
            assert!(
                matches!(&response, Response::Error { code: ErrorCode::Unauthorized, message }
                if message == reason)
            );
        };
        let owner = || manager.store.scoped_pin().unwrap().map(|(scope, _)| scope);
        let ok = |response| assert!(matches!(response, Response::Ack { ok: true, .. }));

        ok(set(Admin, Some("739154")));
        manager.store.set_remember_policy(true).unwrap();
        let files = || ["pin.json", "remembered-host.bin"].map(|f| std::fs::read(dir.join(f)).ok());
        let before = files();
        for pin in [None, Some("849271")] {
            refused(
                set(alice, pin),
                "administrator required for host configuration",
            );
            assert!(
                files() == before,
                "a refusal must not touch the PIN or devices"
            );
        }

        // An account manages its own PIN, and only that one.
        ok(set(Admin, None));
        ok(set(alice, Some("739154")));
        ok(set(alice, Some("849271")));
        assert!(owner() == Some(alice));
        console.switch(Some(bob));
        refused(
            set(bob, None),
            "host configuration belongs to another account",
        );
        assert!(owner() == Some(alice));
        ok(set(Admin, Some("739154")));
        assert!(owner() == Some(Admin));

        // Without a known caller nothing is written.
        assert!(matches!(
            manager.set_unattended_pin(false, None),
            Response::Error { .. }
        ));
        assert!(owner() == Some(Admin));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_pin_is_removed_without_a_waiting_caller_unless_it_protects_the_settings() {
        for local in [LocalSettingsAuth::Off, LocalSettingsAuth::PinOnly] {
            let (dir, manager) = temp_manager("late-pin");
            let _console = store::simulated::Service::start(Some(Console([1; 32])));
            Admin.with_request(|| {
                let on = manager.set_unattended_pin(true, Some("739154"));
                assert!(matches!(on, Response::Ack { ok: true, .. }));
                let remote = RemoteSettingsAccess::AllowAll;
                manager
                    .store
                    .save_settings_protection(0, remote, local, true)
                    .unwrap();
                let off = || manager.set_unattended_pin(false, None);
                let late = crate::caller::while_asked(|| false, off);
                let protects = local == LocalSettingsAuth::PinOnly;
                assert_eq!(matches!(late, Response::Error { .. }), protects);
                assert_eq!(manager.store.has_pin(), protects);
                let policy = manager.store.settings_enforcement().unwrap().policy;
                assert_eq!(policy.local, local);
                assert!(matches!(off(), Response::Ack { ok: true, .. }));
                assert!(!manager.store.has_pin());
            });
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_pin_that_could_not_be_removed_keeps_its_policy_and_devices() {
        use tailnet_desk_protocol::LocalSettingsAuth;
        let (dir, manager) = temp_manager("pin-stays");
        let _console = store::simulated::Service::start(Some(Console([1; 32])));
        Admin.with_request(|| {
            assert!(matches!(
                manager.set_unattended_pin(true, Some("739154")),
                Response::Ack { ok: true, .. }
            ));
            manager.store.set_remember_policy(true).unwrap();
            manager
                .store
                .save_settings_protection(
                    0,
                    RemoteSettingsAccess::AllowAll,
                    LocalSettingsAuth::PinOnly,
                    true,
                )
                .unwrap();
            let failed = manager.set_unattended_pin_with(
                false,
                None,
                || Ok(Admin),
                || Ok(None),
                |_, _| panic!("no configuration to change"),
                |_| panic!("must not save"),
                || Err(ServiceError::Win32("file in use".into())),
                false,
                || true,
                |_| Ok(()),
            );
            assert!(matches!(failed, Response::Error { .. }));
        });
        let policy = manager.store.settings_enforcement().unwrap().policy;
        assert_eq!(policy.local, LocalSettingsAuth::PinOnly);
        assert!(manager.store.has_pin());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_pin_that_cannot_be_read_now_is_neither_replaced_nor_forgotten() {
        use std::os::windows::fs::OpenOptionsExt;
        const RPC_S_SERVER_UNAVAILABLE: u32 = 1722;
        let (dir, manager) = temp_manager("pin-busy");
        let _console = store::simulated::Service::start(Some(Console([1; 32])));
        let ok = |response| assert!(matches!(response, Response::Ack { ok: true, .. }));
        let policy = || manager.store.settings_enforcement().unwrap().policy.local;
        let files = || {
            let names = ["pin.json", "remembered-host.bin", "totp-otc.bin"];
            names.map(|name| std::fs::read(dir.join(name)).unwrap())
        };
        Admin.with_request(|| {
            ok(manager.set_unattended_pin(true, Some("739154")));
            manager.store.set_remember_policy(true).unwrap();
            let remote = RemoteSettingsAccess::AllowAll;
            manager
                .store
                .save_settings_protection(0, remote, LocalSettingsAuth::PinOnly, true)
                .unwrap();
            let before = files();
            for pin in [Some("849271"), None] {
                store::refused::decrypting(1, RPC_S_SERVER_UNAVAILABLE);
                let answer = manager.set_unattended_pin(pin.is_some(), pin);
                assert!(store::refused::decrypting_again(1));
                assert!(matches!(answer, Response::Error { .. }), "{answer:?}");
                assert!(files() == before, "{pin:?}");
            }
            // The PIN cannot be removed, because it is in use, nor read after that.
            let mut held = None;
            let failed = manager.set_unattended_pin_with(
                false,
                None,
                || Ok(Admin),
                || Ok(None),
                |_, _| panic!("no configuration to change"),
                |_| panic!("must not save"),
                || {
                    let mut open = std::fs::OpenOptions::new();
                    open.read(true).share_mode(0);
                    held = Some(open.open(dir.join("pin.json")).unwrap());
                    Err(ServiceError::NotNow("file in use".into()))
                },
                false,
                || true,
                |_| Ok(()),
            );
            assert!(matches!(failed, Response::Error { .. }));
            assert_eq!(policy(), LocalSettingsAuth::PinOnly);
            drop(held);
            assert_eq!(files()[0], before[0]);
            // An administrator can still replace one that is damaged.
            std::fs::write(dir.join("pin.json"), b"damaged").unwrap();
            ok(manager.set_unattended_pin(true, Some("849271")));
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_authenticator_from_the_normal_app_works_at_the_sign_in_screen() {
        use tailnet_desk_protocol::UnattendedAuthMode::{PinAndTotp, TotpOnly};
        let (dir, manager) = temp_manager("prelogin-otp");
        let alice = Console([1; 32]);
        let console = store::simulated::Service::start(Some(alice));
        let ok = |response| assert!(matches!(response, Response::Ack { ok: true, .. }));
        let usable = || manager.store.unattended_policy().unwrap().1;
        alice.with_request(|| {
            ok(manager.set_unattended_pin(true, Some("739154")));
            manager
                .store
                .import_secret("GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ")
                .unwrap();
            manager.set_unattended_auth_mode(TotpOnly).unwrap();
        });
        ok(Admin.with_request(|| manager.set_pre_login_access(true)));
        console.switch(None);
        assert!(usable(), "nobody is signed in, but the key must still work");
        assert!(matches!(
            manager.get_host_snapshot(),
            Response::HostSnapshot { totp_status: Some(status), .. }
                if status.configured && status.mode == TotpOnly
        ));

        console.switch(Some(alice));
        ok(Admin.with_request(|| manager.set_pre_login_access(false)));
        console.switch(None);
        assert!(!usable(), "the key belongs to its account again");

        // Turning it off again finishes what an earlier try left behind.
        assert!(manager.store.promote_totp_owner(Some(alice)).unwrap());
        console.switch(Some(alice));
        ok(Admin.with_request(|| manager.set_pre_login_access(false)));
        console.switch(None);
        assert!(!usable());

        // A key registered later belongs to a standard account. Next to the PIN
        // that is enough. Alone it would lock the administrator's PIN out.
        console.switch(Some(alice));
        ok(Admin.with_request(|| manager.set_pre_login_access(true)));
        Admin.with_request(|| manager.store.clear_secret().unwrap());
        alice.with_request(|| {
            manager
                .store
                .import_secret("GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ")
                .unwrap();
            manager.set_unattended_auth_mode(PinAndTotp).unwrap();
            let refused = manager.set_unattended_auth_mode(TotpOnly).unwrap_err();
            assert!(refused.to_string().contains("administrator required"));
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_standard_account_cannot_put_its_key_in_place_of_another_pin() {
        use tailnet_desk_protocol::UnattendedAuthMode::{PinAndTotp, TotpOnly};
        const KEY: &str = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";
        let (dir, manager) = temp_manager("pin-instead");
        let (alice, bob) = (Console([1; 32]), Console([2; 32]));
        let _console = store::simulated::Service::start(Some(alice));
        let enroll = |mode| {
            let code = store::totp_otc::test_totp_code(KEY, now_unix());
            let code = std::str::from_utf8(&*code).unwrap();
            alice.with_request(|| manager.confirm_totp_setup(KEY, code, mode))
        };
        // Pick an incorrect six-digit code even across a step boundary.
        let now = now_unix();
        let wrong = (0..)
            .map(|n| format!("{n:06}"))
            .find(|code| {
                !HostStore::verify_totp_candidate(KEY, code, now)
                    && !HostStore::verify_totp_candidate(KEY, code, now + 30)
            })
            .unwrap();
        let typo = Request::ConfirmTotpSetup {
            secret_base32: KEY.into(),
            code: wrong,
            mode: TotpOnly,
        };
        for (owner, reason) in [
            (Admin, "administrator required"),
            (bob, "belongs to another account"),
        ] {
            let pin = PinCredential::from_pin("739154").unwrap();
            owner.with_request(|| manager.store.save_pin(&pin).unwrap());
            assert_unauthorized_reason(
                alice.with_request(|| manager.answer(&typo)),
                "access denied: Invalid authenticator code",
            );
            // As a second factor it would make that PIN insufficient.
            for mode in [TotpOnly, PinAndTotp] {
                let refused = enroll(mode).err().unwrap();
                assert!(refused.to_string().contains(reason));
                assert!(!manager.store.totp_status().unwrap().configured);
            }
        }
        let own = PinCredential::from_pin("739154").unwrap();
        alice.with_request(|| manager.store.save_pin(&own).unwrap());
        assert!(enroll(PinAndTotp).is_ok());

        // The administrator's PIN came later. Pre-login access must not make the key of
        // the standard account valid for the whole PC.
        Admin.with_request(|| manager.store.save_pin(&own).unwrap());
        assert!(alice
            .with_request(|| manager.set_unattended_auth_mode(PinAndTotp))
            .is_err());
        let reply = Admin.with_request(|| manager.set_pre_login_access(true));
        assert!(matches!(reply, Response::Ack { ok: true, .. }));
        assert!(manager.store.demote_totp_owner().unwrap().is_none());
        assert!(alice
            .with_request(|| manager.set_unattended_auth_mode(TotpOnly))
            .is_err());
        assert!(Admin
            .with_request(|| manager.set_unattended_auth_mode(TotpOnly))
            .is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn nobody_puts_a_key_in_place_of_a_pin_while_the_settings_are_unread() {
        use std::os::windows::fs::OpenOptionsExt;
        use tailnet_desk_protocol::UnattendedAuthMode::TotpOnly;
        let (dir, manager) = temp_manager("unread-owner");
        let alice = Console([1; 32]);
        let _console = store::simulated::Service::start(Some(alice));
        alice.with_request(|| {
            let on = manager.set_unattended_pin(true, Some("739154"));
            assert!(matches!(on, Response::Ack { ok: true, .. }));
            manager
                .store
                .import_secret("GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ")
                .unwrap();
            manager.store.save_config(&HostConfig::default()).unwrap();
        });
        manager.config_unread.store(true, Ordering::Release);
        let files = || ["pin.json", "totp-otc.bin"].map(|f| std::fs::read(dir.join(f)).unwrap());
        let before = files();
        let set = || alice.with_request(|| manager.set_unattended_auth_mode(TotpOnly));
        let mut open = std::fs::OpenOptions::new();
        open.read(true).share_mode(0);
        let held = open.open(dir.join("host_config.json")).unwrap();
        assert!(set().unwrap_err().is_not_now());
        assert!(files() == before);
        drop(held);
        set().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn new_sign_in_rules_end_what_remembered_devices_were_granted() {
        use tailnet_desk_protocol::UnattendedAuthMode::{PinOnly, TotpOnly};
        const KEY: &str = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";
        let (dir, manager) = temp_manager("rules-devices");
        manager.store.set_remember_policy(true).unwrap();
        let mut book = std::fs::read(dir.join("remembered-host.bin")).unwrap();
        let mut replaced = || {
            let now = std::fs::read(dir.join("remembered-host.bin")).unwrap();
            now != std::mem::replace(&mut book, now.clone())
        };
        assert!(manager.confirm_totp_setup(KEY, "000", TotpOnly).is_err());
        assert!(!replaced(), "a wrong code must not touch the devices");
        let code = store::totp_otc::test_totp_code(KEY, now_unix());
        let code = std::str::from_utf8(&*code).unwrap();
        manager.confirm_totp_setup(KEY, code, TotpOnly).unwrap();
        assert!(replaced());
        manager.set_unattended_auth_mode(PinOnly).unwrap();
        assert!(replaced());
        manager.disable_totp().unwrap();
        assert!(replaced());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn saving_the_same_sign_in_mode_again_ends_nothing() {
        use tailnet_desk_protocol::UnattendedAuthMode::{PinOnly, TotpOnly};
        const KEY: &str = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";
        let (dir, manager) = temp_manager("same-mode");
        manager.store.set_remember_policy(true).unwrap();
        manager.store.import_secret(KEY).unwrap();
        manager.set_unattended_auth_mode(TotpOnly).unwrap();
        let devices = dir.join("remembered-host.bin");
        let read = || std::fs::read(&devices).unwrap();
        let book = read();
        // This worker does not answer, so any order to it would fail.
        let _silent = attach_test_worker(&manager, Duration::from_secs(3));
        let status = manager.set_unattended_auth_mode(TotpOnly).unwrap();
        assert!(matches!(
            status,
            Response::TotpStatusResponse { status } if status.configured && status.mode == TotpOnly
        ));
        assert!(manager.worker.lock().unwrap().is_some());
        assert_eq!(read(), book, "the devices have to sign in again");

        // Another mode, and whatever was not finished or cannot be read, is saved in full.
        manager.worker.lock().unwrap().take();
        let save = |mode| manager.set_unattended_auth_mode(mode).unwrap();
        save(PinOnly);
        assert_ne!(read(), book);
        let reset = dir.join("remembered-host.revoked");
        std::fs::write(&reset, b"1").unwrap();
        save(PinOnly);
        assert!(!reset.exists());
        let book = read();
        manager.transition.lock().unwrap().pending_reset = true;
        save(PinOnly);
        assert_ne!(read(), book);
        let book = read();
        save(PinOnly);
        assert_eq!(read(), book, "that reset is finished");
        std::fs::write(&devices, b"damaged").unwrap();
        save(PinOnly);
        assert_ne!(read(), b"damaged");
        std::fs::write(dir.join("totp-otc.bin"), b"damaged").unwrap();
        assert!(manager.set_unattended_auth_mode(PinOnly).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_list_that_cannot_be_read_now_is_not_reset_by_the_same_sign_in_mode() {
        use tailnet_desk_protocol::UnattendedAuthMode::{PinOnly, TotpOnly};
        const RPC_S_SERVER_UNAVAILABLE: u32 = 1722;
        let (dir, manager) = temp_manager("same-mode-busy");
        manager.store.set_remember_policy(true).unwrap();
        manager
            .store
            .import_secret("GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ")
            .unwrap();
        manager.set_unattended_auth_mode(TotpOnly).unwrap();
        let files = || {
            let names = ["remembered-host.bin", "totp-otc.bin"];
            names.map(|name| std::fs::read(dir.join(name)).unwrap())
        };
        let before = files();
        let mut refused = 0;
        for skip in 0.. {
            store::refused::decrypting_after(skip, 1, RPC_S_SERVER_UNAVAILABLE);
            let answer = manager.set_unattended_auth_mode(TotpOnly);
            let reached = store::refused::decrypting_again(1);
            assert!(files() == before, "{skip}: something was saved");
            if !reached {
                answer.unwrap();
                break;
            }
            // The last read only makes the answer.
            refused += u32::from(answer.is_err_and(|err| err.is_not_now()));
        }
        assert!(refused >= 2, "the mode, then the devices: {refused}");
        // Nor by another mode, if the list itself cannot be read.
        store::refused::decrypting_after(1, 1, RPC_S_SERVER_UNAVAILABLE);
        let answer = manager.set_unattended_auth_mode(PinOnly);
        store::refused::decrypting_again(1);
        assert!(answer.is_err_and(|err| err.is_not_now()) && files() == before);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn system_log_clear_denies_missing_principal_and_non_admin_even_with_system_label() {
        let _console = store::simulated::Service::start(Some(ALICE));
        let (dir, manager) = temp_manager("clear-guard");
        let clear = || {
            manager.answer(&Request::ClearSecurityLog {
                actor_label: "SYSTEM".into(),
            })
        };
        assert_unauthorized_reason(clear(), "access denied: missing settings principal");
        assert_unauthorized_reason(
            ALICE.with_request(clear),
            "access denied: administrator required to clear security log",
        );
        assert_unauthorized(BOB.with_request(clear));
        assert!(!dir.join("security-log.bin").exists());
        if dir.exists() {
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn system_log_clear_requires_settings_proof_before_elevation_and_again_on_retry() {
        let user = crate::caller::Caller {
            sid: "S-1-5-21-11-22-33-44".into(),
            session: 1,
            admin: false,
        };
        let security = crate::PipeSecurityConfig {
            allowed_user_sid: Some(user.sid.clone()),
            ..Default::default()
        };
        let clear = Request::ClearSecurityLog {
            actor_label: "SYSTEM".into(),
        };
        let scope = user.authorize(&security, 1, &clear).unwrap();
        assert!(matches!(scope, Console(_)));
        let _console = store::simulated::Service::start(Some(scope));
        let (dir, manager) = scope.with_request(|| locked_manager("clear-proof"));
        manager.store.audit(Access, "peerPolicyChanged", None, "");
        let refused = |actor: SettingsScope, reason| {
            assert_unauthorized_reason(actor.with_request(|| manager.answer(&clear)), reason);
            let log = manager.store.read_security_log(now_unix()).unwrap();
            assert!(log.iter().any(|e| e.event == "peerPolicyChanged"));
            assert!(!log.iter().any(|e| e.event == "cleared"));
        };
        refused(scope, "settings auth required: pin");
        refused(Admin, "settings auth required: pin");
        assert!(scope.with_request(|| unlock_with_pin(&manager)));
        refused(
            scope,
            "access denied: administrator required to clear security log",
        );
        scope.with_request(|| manager.lock_settings());
        refused(Admin, "settings auth required: pin");
        assert!(scope.with_request(|| unlock_with_pin(&manager)));
        assert!(matches!(
            Admin.with_request(|| manager.answer(&clear)),
            Response::SecurityLog { entries } if entries.len() == 1 && entries[0].event == "cleared"
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn disarm_persists_across_restart_can_be_cancelled_and_expires_once() {
        let (dir, manager) = temp_manager("disarm");
        let deadline = now_unix() + 600;
        assert!(matches!(
            manager.set_host_enabled(true),
            Response::Ack { ok: true, .. }
        ));
        manager.set_host_disarm_at(Some(deadline));
        let restarted = HostManager::new(manager.store.clone());
        restarted.check_disarm(deadline - 1);
        assert!(restarted.is_enabled());
        restarted.set_host_disarm_at(None);
        restarted.check_disarm(deadline);
        assert!(restarted.is_enabled());
        restarted.set_host_disarm_at(Some(deadline));
        restarted.check_disarm(deadline);
        restarted.check_disarm(deadline + 1);
        let saved = manager.store.load_config().unwrap();
        assert!(!saved.enabled);
        assert_eq!(saved.options.host_disarm_at_unix, None);
        let entries = manager.store.read_security_log(now_unix()).unwrap();
        assert_eq!(
            entries.iter().filter(|e| e.event == "hostDisarmed").count(),
            1
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// What a snapshot shows of the options, and the number of that state.
    fn on_show(manager: &HostManager) -> (ServiceHostOptions, Switch) {
        let Response::HostSnapshot { options, state, .. } = manager.get_host_snapshot() else {
            panic!("no snapshot");
        };
        assert!(state.is_some());
        let press = Switch {
            shown: state,
            ..true.into()
        };
        (*options.unwrap(), press)
    }

    fn assert_state_changed(reply: Response) {
        let Response::Error { message, .. } = reply else {
            panic!("not refused: {reply:?}");
        };
        assert_eq!(message, STATE_CHANGED_MSG);
    }

    fn assert_ok(reply: Response) {
        assert!(matches!(reply, Response::Ack { ok: true, .. }), "{reply:?}");
    }

    /// A press that changes only this one option.
    fn press(
        manager: &HostManager,
        set: impl Fn(&mut ServiceHostOptions, bool),
        on: bool,
    ) -> Response {
        let [mut options, mut was] = [(); 2].map(|()| ServiceHostOptions::default());
        set(&mut options, on);
        set(&mut was, !on);
        crate::requests::dispatch_with_manager(
            &Request::SetHostOptions {
                options,
                was: Some(was),
                state: None,
            },
            Some(manager),
        )
        .unwrap()
    }

    #[test]
    fn a_change_of_an_option_can_name_the_state_that_it_is_for() {
        let _console = store::simulated::Service::start(Some(ALICE));
        let _registry = store::simulated::UacControl::start(Some(1));
        let (dir, manager) = temp_manager("admin-option");
        let cfg = manager.config().clone();
        manager.store.save_config_in_scope(Admin, &cfg).unwrap();
        manager.store.save_pin_in_scope(Admin, &some_pin()).unwrap();
        let pin = std::fs::read(dir.join("pin.json")).unwrap();
        let snapshot = || manager.state(&manager.config(), &manager.state_now());
        let (options, seen) = snapshot();
        let change = |on: bool, state| {
            let (mut wanted, mut was) = (options.clone(), options.clone());
            wanted.share_clipboard_to_viewer = on;
            was.share_clipboard_to_viewer = !on;
            let was = Some(was);
            let request = Request::SetHostOptions {
                options: wanted,
                was,
                state,
            };
            Admin.with_request(|| manager.answer(&request))
        };
        let shared = || snapshot().0.share_clipboard_to_viewer;
        let old = shared();
        let mut wanted = options.clone();
        wanted.share_clipboard_to_viewer = !old;
        let request = |next| Request::SetHostOptions {
            options: next,
            was: Some(options.clone()),
            state: Some(seen),
        };
        let mut uac = options.clone();
        uac.allow_uac_control = !uac.allow_uac_control;
        assert_unauthorized_reason(
            ALICE.with_request(|| manager.answer(&request(uac))),
            "administrator required for host configuration",
        );
        let mut mixed = wanted.clone();
        mixed.allow_uac_control = !mixed.allow_uac_control;
        assert_state_changed(ALICE.with_request(|| manager.answer(&request(mixed.clone()))));
        assert_state_changed(Admin.with_request(|| manager.answer(&request(mixed))));
        assert_state_changed(BOB.with_request(|| manager.answer(&request(wanted.clone()))));
        assert_eq!(shared(), old);
        assert_ok(ALICE.with_request(|| manager.answer(&request(wanted))));
        assert_eq!(shared(), !old);
        // Somebody was faster, here this very change.
        assert_state_changed(change(old, Some(seen)));
        assert_eq!(shared(), !old);
        assert_ok(change(old, Some(snapshot().1)));
        // Without it everything is as before.
        assert_ok(change(!old, None));
        assert_eq!(shared(), !old);
        assert!(owner_of(&manager) == Some(Admin));
        assert!(std::fs::read(dir.join("pin.json")).unwrap() == pin);
        // Without a pending stop, a saved "on" is a conflicting change.
        let cfg = manager.store.load_config().unwrap();
        let started = HostConfig {
            enabled: true,
            ..cfg.clone()
        };
        manager.store.save_config_in_scope(Admin, &started).unwrap();
        assert_state_changed(change(old, Some(snapshot().1)));
        assert_eq!(manager.store.load_config().unwrap(), started);
        // Even the current state cannot authorize the helper on a console-owned host.
        manager.store.save_config_in_scope(ALICE, &cfg).unwrap();
        assert_state_changed(change(old, Some(snapshot().1)));
        assert!(owner_of(&manager) == Some(ALICE));
        assert_eq!(shared(), !old);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn every_change_of_what_is_on_show_gives_another_state() {
        let (dir, manager) = temp_manager("state");
        let alice = Some(Console([1; 32]));
        let console = store::simulated::Service::start(alice);
        let admin = |op: &dyn Fn() -> Response| Admin.with_request(op);
        let state = || Admin.with_request(|| on_show(&manager).1.shown.unwrap());
        let mut seen = vec![state()];
        let mut changed = |what: &str| {
            let now = state();
            assert_eq!(now, state(), "{what}: only a change counts");
            assert!(!seen.contains(&now), "{what}");
            seen.push(now);
        };
        assert_ok(admin(&|| manager.set_allow_hevc(true)));
        changed("an option");
        assert_ok(admin(&|| manager.set_host_enabled(true)));
        changed("on");
        let soon = now_unix() + 600;
        admin(&|| manager.set_host_disarm_at(Some(soon)));
        changed("a timer");
        manager.check_disarm(soon);
        assert!(!manager.is_enabled());
        changed("off by the timer");
        console.switch(Some(Console([2; 32])));
        changed("another user");
        console.switch(alice);
        // Nothing has dropped the timer yet: not its end, only that it has passed counts here.
        manager.config().options.host_disarm_at_unix = Some(now_unix() + 1);
        changed("a short timer");
        std::thread::sleep(Duration::from_millis(2100));
        assert_eq!(
            Admin
                .with_request(|| on_show(&manager))
                .0
                .host_disarm_at_unix,
            None,
            "hosting would start without it"
        );
        changed("its time has passed");
        let restarted = HostManager::new(manager.store.clone());
        let first = Admin.with_request(|| on_show(&restarted).1.shown.unwrap());
        assert!(!seen.contains(&first), "a restart");
        let _ = std::fs::remove_dir_all(dir);
    }

    // Case a: nothing was ever stored but a PIN.
    #[test]
    fn hosting_before_sign_in_starts_with_the_defaults_that_were_on_show() {
        let (dir, manager) = temp_manager("defaults-on-show");
        let alice = Console([1; 32]);
        let _console = store::simulated::Service::start(Some(alice));
        let _registry = store::simulated::UacControl::start(None);
        assert_ok(alice.with_request(|| manager.set_unattended_pin(true, Some("739154"))));
        let (shown, press) = alice.with_request(|| on_show(&manager));
        assert!(!shown.share_clipboard_to_viewer && !shown.allow_uac_control);
        assert_ok(Admin.with_request(|| manager.set_pre_login_access(press)));
        let started = manager.store.load_config().unwrap();
        assert!(started.enabled);
        let expected = ServiceHostOptions {
            allow_uac_control: true,
            ..shown
        };
        assert_eq!(started.options, expected);
        let _ = std::fs::remove_dir_all(dir);
    }

    // Cases b and d, and a timer that has passed without having been dropped.
    #[test]
    fn hosting_starts_only_from_the_state_that_was_on_show() {
        let clip = |o: &mut ServiceHostOptions, on| o.share_clipboard_to_viewer = on;
        let (dir, manager) = temp_manager("start-as-shown");
        manager
            .store
            .save_pin(&PinCredential::from_pin("482913").unwrap())
            .unwrap();
        // Off when the request arrives, or while Tailscale is asked.
        for before in [true, false] {
            assert_ok(press(&manager, clip, before));
            let (options, on) = on_show(&manager);
            assert_eq!(options.share_clipboard_to_viewer, before);
            if before {
                assert_ok(press(&manager, clip, false));
            }
            assert_state_changed(manager.set_enabled_with(on, None, || {
                assert!(!before, "refused before anything else");
                assert_ok(press(&manager, clip, true));
                Ok(None)
            }));
            assert!(!manager.is_enabled());
            assert_eq!(manager.config().options.share_clipboard_to_viewer, !before);
            assert_state_changed(manager.set_pre_login_access(on));
            assert!(!manager.is_enabled());
        }
        // On a busy PC it can be over before it is stored, and is dropped then.
        let (late, on) = loop {
            let late = now_unix() + 2;
            assert!(matches!(
                manager.set_host_disarm_at(Some(late)),
                Response::HostSnapshot { .. }
            ));
            let on = on_show(&manager).1;
            if now_unix() < late {
                break (late, on);
            }
        };
        std::thread::sleep(Duration::from_millis(2100));
        assert_eq!(manager.config().options.host_disarm_at_unix, Some(late));
        assert_state_changed(manager.set_host_enabled_with_options(on, None));
        // What is on show now starts, and once it runs, a press on "off" needs no state.
        assert_ok(manager.set_host_enabled_with_options(on_show(&manager).1, None));
        assert!(manager.is_enabled());
        assert_eq!(manager.config().options.host_disarm_at_unix, None);
        let _ = std::fs::remove_dir_all(dir);
    }

    // Case j.
    #[test]
    fn hosting_that_the_timer_ended_does_not_come_back_with_access_before_sign_in() {
        let (dir, manager) = temp_manager("timer-before-uac");
        manager
            .store
            .save_pin(&PinCredential::from_pin("482913").unwrap())
            .unwrap();
        assert_ok(manager.set_host_enabled(true));
        let deadline = now_unix() + 600;
        manager.set_host_disarm_at(Some(deadline));
        let on = on_show(&manager).1;
        manager.check_disarm(deadline);
        assert_state_changed(manager.set_pre_login_access(on));
        assert!(!manager.is_enabled());

        // The same while the request is under way.
        assert_state_changed(manager.set_pre_login_access_with(
            on_show(&manager).1,
            || manager.store.write_scope(),
            || manager.store.scoped_config(),
            || manager.store.scoped_pin(),
            || None,
            |_, _| panic!("must not save"),
            |_, _| panic!("must not save"),
            false,
            || true,
            |_| panic!("must not touch the policy"),
            || {
                assert_ok(manager.set_allow_hevc(true));
                Ok(None)
            },
        ));
        assert!(!manager.is_enabled());
        let _ = std::fs::remove_dir_all(dir);
    }

    // Case f.
    #[test]
    fn an_administrator_starts_with_the_options_of_nobody_but_the_active_user() {
        let vdd = |o: &mut ServiceHostOptions, on| o.allow_remote_vdd_control = on;
        let (alice, bob) = (Console([1; 32]), Console([2; 32]));
        for pre_login in [false, true] {
            for active in [alice, bob] {
                let (dir, manager) = temp_manager("no-heir");
                let console = store::simulated::Service::start(Some(alice));
                assert_ok(alice.with_request(|| press(&manager, vdd, true)));
                console.switch(Some(active));
                Admin.with_request(|| {
                    assert_ok(manager.set_unattended_pin(true, Some("739154")));
                    let (shown, on) = on_show(&manager);
                    assert_eq!(shown.allow_remote_vdd_control, active == alice);
                    assert_ok(if pre_login {
                        manager.set_pre_login_access(on)
                    } else {
                        manager.set_host_enabled_with_options(on, None)
                    });
                });
                let (owner, stored) = manager.store.scoped_config().unwrap().unwrap();
                assert!(owner == Admin && stored.enabled);
                assert_eq!(stored.options.allow_remote_vdd_control, active == alice);
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    // Cases h and i.
    #[test]
    fn a_press_changes_one_option_whatever_the_others_are() {
        let vdd = |o: &mut ServiceHostOptions, on| o.allow_remote_vdd_control = on;
        let (dir, manager) = temp_manager("one-option");
        let passed = now_unix() - 5;
        let stored = HostConfig {
            enabled: true,
            pre_login_access_enabled: true,
            pre_login_origin: Some(PreLoginOrigin::Admin),
            pre_login_prev_uac: Some(true),
            options: ServiceHostOptions {
                share_clipboard_to_viewer: false,
                auto_lock_on_disconnect: true,
                allow_uac_control: false,
                host_disarm_at_unix: Some(passed),
                ..store::default_host_options()
            },
        };
        manager.store.save_config(&stored).unwrap();
        *manager.config() = stored.clone();
        assert_ok(press(&manager, vdd, true));
        let mut expected = stored;
        expected.options.allow_remote_vdd_control = true;
        // Neither the timer of a running connection nor the choice about UAC.
        assert_eq!(*manager.config(), expected);
        assert_eq!(manager.store.load_config().unwrap(), expected);
        assert_eq!(on_show(&manager).0.host_disarm_at_unix, Some(passed));

        // The console user changes the options that have a request of their own.
        let user = Console([1; 32]);
        let _console = store::simulated::Service::start(Some(user));
        manager
            .store
            .save_config_in_scope(Admin, &expected)
            .unwrap();
        user.with_request(|| {
            assert_ok(manager.set_allow_hevc(true));
            assert_ok(manager.set_allow_host_curtain(true));
            assert_unauthorized(press(&manager, vdd, false));
        });
        expected.options.allow_hevc = true;
        expected.options.allow_host_curtain = true;
        let (owner, now) = manager.store.scoped_config().unwrap().unwrap();
        assert!(owner == Admin);
        assert_eq!(now, expected);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// As an app before 1.3.9 sends a change: with all the options that it has seen.
    fn press_all(
        manager: &HostManager,
        set: impl Fn(&mut ServiceHostOptions, bool),
        on: bool,
    ) -> Response {
        let mut options = manager.config().options.clone();
        options.allow_uac_control = manager.allow_uac_control();
        set(&mut options, on);
        let request = Request::SetHostOptions {
            options,
            was: None,
            state: None,
        };
        crate::requests::dispatch_with_manager(&request, Some(manager)).unwrap()
    }

    #[test]
    fn a_change_that_waited_is_judged_by_what_is_in_force_when_it_is_stored() {
        let clip = |o: &mut ServiceHostOptions, on| o.share_clipboard_to_viewer = on;
        let (dir, manager) = temp_manager("judged-late");
        let user = Console([1; 32]);
        let _console = store::simulated::Service::start(Some(user));
        user.with_request(|| {
            assert_ok(manager.set_unattended_pin(true, Some("739154")));
            assert_ok(press(&manager, clip, true));
        });
        let (remote, local) = (RemoteSettingsAccess::AllowAll, LocalSettingsAuth::PinOnly);
        let protect = || {
            (manager.store)
                .save_settings_protection(0, remote, local, true)
                .unwrap();
        };
        Admin.with_request(protect);
        manager.settings_access.invalidate_all_leases();
        for old in [false, true] {
            manager.config().options.share_clipboard_to_viewer = true;
            std::thread::scope(|scope| {
                let guard = manager.lifecycle();
                let late = scope.spawn(|| {
                    let _console = store::simulated::Service::start(Some(user));
                    user.with_request(|| {
                        if old {
                            press_all(&manager, clip, true)
                        } else {
                            press(&manager, clip, true)
                        }
                    })
                });
                while manager.lifecycle_waiting.load(Ordering::Acquire) == 0 {
                    std::thread::sleep(Duration::from_millis(5));
                }
                // It would change nothing yet. Then somebody turns the option off.
                manager.config().options.share_clipboard_to_viewer = false;
                drop(guard);
                assert_unauthorized(late.join().unwrap());
            });
            assert!(!manager.config().options.share_clipboard_to_viewer);
            // What changes nothing passes without an unlock, as ever.
            assert_ok(user.with_request(|| {
                if old {
                    press_all(&manager, clip, false)
                } else {
                    press(&manager, clip, false)
                }
            }));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn hosting_does_not_start_while_nobody_knows_whose_options_are_stored() {
        use std::os::windows::fs::OpenOptionsExt;

        for pre_login in [false, true] {
            let (dir, manager) = temp_manager("owner-unread");
            let vdd = |o: &mut ServiceHostOptions, on| o.allow_remote_vdd_control = on;
            let (alice, bob) = (Console([1; 32]), Console([2; 32]));
            let console = store::simulated::Service::start(Some(alice));
            assert_ok(alice.with_request(|| press(&manager, vdd, true)));
            console.switch(Some(bob));
            let hold = || {
                std::fs::OpenOptions::new()
                    .read(true)
                    .share_mode(0)
                    .open(dir.join("host_config.json"))
                    .unwrap()
            };
            // The file is busy from the last look at the owner on, or from the start.
            let mut held = None;
            let reply = Admin.with_request(|| {
                if pre_login {
                    held = Some(hold());
                    return manager.set_pre_login_access(true);
                }
                let looks = Cell::new(0);
                let held = std::cell::RefCell::new(&mut held);
                manager.activate_with(
                    manager.asked(true.into()),
                    None,
                    || Ok(None),
                    || {
                        looks.set(looks.get() + 1);
                        if looks.get() == 2 {
                            **held.borrow_mut() = Some(hold());
                        }
                        Ok((Admin, true))
                    },
                    |_| panic!("must not save the options of another account"),
                )
            });
            drop(held.expect("the file was not busy"));
            let Response::Error { message, .. } = reply else {
                panic!("not refused: {reply:?}");
            };
            assert_ne!(message, STATE_CHANGED_MSG);
            assert!(!manager.is_enabled());
            // Once it can be read, the defaults of this account are used.
            Admin.with_request(|| {
                assert_ok(manager.set_host_enabled(true));
                assert!(!on_show(&manager).0.allow_remote_vdd_control);
            });
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn access_before_sign_in_starts_for_the_user_that_was_checked() {
        let (alice, bob) = (Console([1; 32]), Console([2; 32]));
        let vdd = |o: &mut ServiceHostOptions, on| o.allow_remote_vdd_control = on;
        for (before, after) in [(alice, bob), (bob, alice)] {
            let (dir, manager) = temp_manager("one-user");
            let console = store::simulated::Service::start(Some(alice));
            alice.with_request(|| {
                assert_ok(manager.set_unattended_pin(true, Some("739154")));
                assert_ok(press(&manager, vdd, true));
            });
            console.switch(Some(before));
            Admin.with_request(|| {
                let on = on_show(&manager).1;
                // The other one signs in between the look at the user and the end.
                let reply = manager.set_pre_login_access_with(
                    on,
                    || manager.store.write_scope(),
                    || manager.store.scoped_config(),
                    || manager.store.scoped_pin(),
                    || {
                        let was = SettingsScope::active_console();
                        console.switch(Some(after));
                        was
                    },
                    |scope, pin| manager.store.save_pin_in_scope(scope, pin),
                    |scope, cfg| manager.store.save_config_in_scope(scope, cfg),
                    false,
                    || false,
                    |_| Ok(()),
                    || Ok(None),
                );
                if before == alice {
                    assert_ok(reply);
                    // Exactly what was on show, and all of it from the same account.
                    assert!(manager.config().options.allow_remote_vdd_control);
                } else {
                    assert_unauthorized(reply);
                    assert!(!manager.is_enabled());
                }
            });
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn hosting_survives_a_settings_file_that_is_busy_during_startup() {
        use std::os::windows::fs::OpenOptionsExt;

        let (dir, manager) = temp_manager("busy-startup");
        assert!(matches!(
            manager.set_host_enabled(true),
            Response::Ack { ok: true, .. }
        ));
        let mut open = std::fs::OpenOptions::new();
        let config = dir.join("host_config.json");
        let held = open.read(true).share_mode(0).open(config).unwrap();
        store::refused::then(move || drop(held));
        let restarted = HostManager::new(manager.store.clone());
        assert!(!store::refused::is_waiting(), "the file was not busy");
        assert!(!restarted.config_unread.load(Ordering::Acquire));
        assert!(restarted.is_enabled());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn settings_that_cannot_be_read_at_startup_are_not_replaced_by_defaults() {
        use std::os::windows::fs::OpenOptionsExt;

        type Change = fn(&HostManager) -> Response;
        let changes: [(&str, Change); 5] = [
            ("hevc", |m| m.set_allow_hevc(true)),
            ("options", |m| {
                m.set_host_options(ServiceHostOptions {
                    allow_hevc: true,
                    ..store::default_host_options()
                })
            }),
            ("pin", |m| m.set_unattended_pin(false, None)),
            ("prelogin", |m| m.set_pre_login_access(false)),
            ("on", |m| m.set_host_enabled(true)),
        ];
        for (tag, change) in changes {
            for turned_off in [false, true] {
                let (dir, manager) = temp_manager(&format!("unread-{tag}"));
                let stored = HostConfig {
                    enabled: true,
                    pre_login_access_enabled: true,
                    pre_login_origin: Some(PreLoginOrigin::Admin),
                    pre_login_prev_uac: Some(true),
                    options: ServiceHostOptions {
                        auto_lock_on_disconnect: true,
                        ..store::default_host_options()
                    },
                };
                manager.store.save_config(&stored).unwrap();
                let held = std::fs::OpenOptions::new()
                    .read(true)
                    .share_mode(0)
                    .open(dir.join("host_config.json"))
                    .unwrap();
                let manager = HostManager::new(manager.store.clone());
                assert!(!manager.is_enabled(), "{tag}");
                let failed = |reply| matches!(reply, Response::Error { .. });
                assert!(failed(change(&manager)), "{tag}");
                assert!(!manager.is_enabled(), "{tag}");
                // Nobody gets the defaults to send back later, nor passes as "no change".
                assert!(failed(manager.get_host_snapshot()), "{tag}");
                assert!(failed(manager.refresh_pre_login_status()), "{tag}");
                let unchanged = Request::SetHostOptions {
                    was: None,
                    state: None,
                    options: ServiceHostOptions {
                        allow_uac_control: manager.allow_uac_control(),
                        ..HostConfig::default().options
                    },
                };
                assert!(manager.authorize_settings_request(&unchanged).is_err());
                if turned_off {
                    assert!(failed(manager.set_host_enabled(false)), "{tag}");
                }
                drop(held);

                assert_eq!(manager.is_enabled(), !turned_off, "{tag}");
                let restarted = HostManager::new(manager.store.clone());
                assert_eq!(restarted.is_enabled(), !turned_off, "{tag}");
                assert!(matches!(
                    manager.get_host_snapshot(),
                    Response::HostSnapshot { enabled, auto_lock_on_disconnect: true, .. }
                        if enabled != turned_off
                ));
                let reply = change(&manager);
                assert!(matches!(reply, Response::Ack { ok: true, .. }), "{tag}");
                let on = !turned_off || tag == "on";
                assert_eq!(manager.is_enabled(), on, "{tag}");
                let saved = manager.store.load_config().unwrap();
                assert_eq!(saved.enabled, on, "{tag}");
                assert_eq!(saved.options.auto_lock_on_disconnect, tag != "options");
                drop(manager);
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[test]
    fn no_access_is_given_while_the_host_settings_are_unread() {
        use std::os::windows::fs::OpenOptionsExt;
        use DefaultInboundPolicy as Host;
        use PeerInboundPolicy as Peer;

        const NETWORK: &str = "home.ts.net";
        type Change = fn(&HostManager) -> Response;
        fn rule(m: &HostManager, network: &str, peer: &str, policy: Peer) -> Response {
            m.set_peer_inbound_policy(network, peer, "OFFICE", "100.64.1.2", policy)
        }
        fn view_only(m: &HostManager, on: bool) -> Response {
            m.set_peer_view_only(NETWORK, "limited", "OFFICE", "100.64.1.2", on)
        }
        let loosen: [Change; 9] = [
            |m| view_only(m, false),
            |m| rule(m, NETWORK, "blocked", Peer::AlwaysApprove),
            |m| rule(m, NETWORK, "blocked", Peer::Default),
            // This clears the rule although it belongs to another tailnet.
            |m| rule(m, "", "blocked", Peer::Default),
            |m| rule(m, "other.ts.net", "blocked", Peer::Default),
            |m| rule(m, NETWORK, "new", Peer::Trusted),
            |m| m.set_default_inbound_policy(Host::AllowAll),
            |m| m.set_default_inbound_policy(Host::AlwaysApprove),
            |m| m.set_remember_policy(true),
        ];
        let tighten: [Change; 6] = [
            |m| view_only(m, true),
            |m| rule(m, NETWORK, "blocked", Peer::Blocked),
            |m| rule(m, NETWORK, "trusted", Peer::Default),
            |m| rule(m, NETWORK, "new", Peer::Blocked),
            |m| m.set_default_inbound_policy(Host::AllowlistOnly),
            |m| m.set_remember_policy(false),
        ];
        let ok = |reply: &Response| {
            matches!(
                reply,
                Response::Ack { ok: true, .. } | Response::HostSnapshot { .. }
            )
        };
        for (changes, loosens) in [(&loosen[..], true), (&tighten[..], false)] {
            for (index, change) in changes.iter().enumerate() {
                let (dir, manager) = temp_manager("unread-policy");
                assert!(ok(&view_only(&manager, true)));
                assert!(ok(&rule(&manager, NETWORK, "blocked", Peer::Blocked)));
                assert!(ok(&rule(&manager, NETWORK, "trusted", Peer::Trusted)));
                assert!(ok(&manager.set_default_inbound_policy(Host::AllowlistOnly)));
                assert!(ok(&manager.set_remember_policy(false)));
                manager.store.save_config(&HostConfig::default()).unwrap();
                let policies = |m: &HostManager| {
                    let of = |peer| m.store.peer_inbound_policy(NETWORK, peer).unwrap();
                    (
                        ["blocked", "trusted", "new"].map(of),
                        m.store.peer_view_only(NETWORK, "limited").unwrap(),
                        m.store.default_inbound_policy().unwrap(),
                        m.store.device_access(now_unix()).unwrap().enabled,
                    )
                };
                let before = policies(&manager);

                let held = std::fs::OpenOptions::new()
                    .read(true)
                    .share_mode(0)
                    .open(dir.join("host_config.json"))
                    .unwrap();
                let manager = HostManager::new(manager.store.clone());
                let reply = change(&manager);
                if loosens {
                    // The app knows this text as a refusal that saved nothing.
                    assert!(
                        matches!(&reply, Response::Error { code: ErrorCode::Unauthorized, message }
                            if message == UNAVAILABLE_DENIAL.message),
                        "{index}"
                    );
                    assert!(policies(&manager) == before, "{index}");
                } else {
                    assert!(ok(&reply), "{index}");
                }
                drop(held);
                assert!(ok(&change(&manager)), "{index}");
                let changed = policies(&manager) != before;
                assert_eq!(changed, loosens || matches!(index, 2 | 3), "{index}");
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[test]
    fn an_expired_timer_neither_records_nor_cancels_anything_while_hosting_is_off() {
        let ok = |reply| assert!(matches!(reply, Response::Ack { ok: true, .. }));
        let (dir, manager) = temp_manager("disarm-while-off");
        let deadline = now_unix() + 600;
        let timer = || {
            let cfg = manager.store.load_config().unwrap();
            cfg.options.host_disarm_at_unix
        };
        ok(manager.set_host_enabled(true));
        manager.set_host_disarm_at(Some(deadline));
        ok(manager.set_host_enabled(false));
        // Hosting turned on again in time still ends at the chosen moment.
        manager.check_disarm(deadline - 1);
        assert_eq!(timer(), Some(deadline));

        // Nothing is being turned on when the time comes.
        manager.check_disarm(deadline);
        assert_eq!(timer(), None);
        ok(manager.set_host_enabled(true));
        manager.check_disarm(deadline + 1);
        assert!(manager.is_enabled());

        // The supervisor did not get to look at an expired timer in time, or only
        // while hosting is being turned on again.
        for looks in [false, true] {
            ok(manager.set_host_enabled(false));
            manager.config.lock().unwrap().options.host_disarm_at_unix = Some(now_unix() - 1);
            ok(manager.set_enabled_with(true, None, || {
                if looks {
                    manager.check_disarm(now_unix());
                }
                Ok(None)
            }));
            assert_eq!(timer(), None);
            manager.check_disarm(now_unix());
            assert!(manager.is_enabled());
        }

        let entries = manager.store.read_security_log(now_unix()).unwrap();
        assert!(entries.iter().all(|e| e.event != "hostDisarmed"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn hosting_that_is_still_being_turned_on_cannot_outlive_its_timer() {
        let ok = |reply| assert!(matches!(reply, Response::Ack { ok: true, .. }));
        let refused = |reply| assert!(matches!(reply, Response::Ack { ok: false, .. }));
        let (dir, manager) = temp_manager("disarm-while-starting");
        let timer = || manager.config().options.host_disarm_at_unix;

        // The supervisor sees the time come first and drops the timer.
        let deadline = now_unix() + 600;
        manager.set_host_disarm_at(Some(deadline));
        refused(manager.set_enabled_with(true, None, || {
            manager.check_disarm(deadline);
            Ok(None)
        }));
        assert!(!manager.is_enabled());
        assert_eq!(timer(), None);

        // Tailscale is ready first, but only after the time has passed.
        manager.set_host_disarm_at(Some(now_unix() + 2));
        refused(manager.set_enabled_with(true, None, || {
            while timer().is_some_and(|at| at > now_unix()) {
                std::thread::sleep(Duration::from_millis(50));
            }
            Ok(None)
        }));
        assert!(!manager.is_enabled());
        assert!(!manager.store.load_config().unwrap().enabled);

        // The same while the request still waits for its turn or is being checked.
        let wait = |at: u64| {
            while now_unix() < at {
                std::thread::sleep(Duration::from_millis(50));
            }
        };
        for waits_for_lock in [true, false] {
            let at = now_unix() + 2;
            manager.set_host_disarm_at(Some(at));
            let transition = waits_for_lock.then(|| manager.transition.lock().unwrap());
            std::thread::scope(|scope| {
                let request = scope.spawn(|| {
                    manager.activate_with(
                        manager.asked(true.into()),
                        None,
                        || Ok(None),
                        || {
                            wait(at);
                            Ok((SettingsScope::LocalUser, false))
                        },
                        |next| manager.store.save_config(next),
                    )
                });
                wait(at);
                drop(transition);
                refused(request.join().unwrap());
            });
            assert!(!manager.is_enabled());
        }

        // Asking again after the time works, and a later time still applies.
        ok(manager.set_host_enabled(true));
        assert_eq!(timer(), None);
        ok(manager.set_host_enabled(false));
        manager.set_host_disarm_at(Some(deadline));
        ok(manager.set_host_enabled(true));
        assert_eq!(timer(), Some(deadline));

        let entries = manager.store.read_security_log(now_unix()).unwrap();
        assert!(entries.iter().all(|e| e.event != "hostDisarmed"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_timer_used_up_while_a_request_waits_still_counts() {
        let ok = |reply| assert!(matches!(reply, Response::Ack { ok: true, .. }));
        let refused = |reply| assert!(matches!(reply, Response::Ack { ok: false, .. }));
        let (dir, manager) = temp_manager("disarm-while-waiting");
        let pin = PinCredential::from_pin("482913").unwrap();
        manager.store.save_pin(&pin).unwrap();
        let turn_on = |asked| {
            manager.activate_with(
                asked,
                None,
                || Ok(None),
                || Ok((SettingsScope::LocalUser, false)),
                |next| manager.store.save_config(next),
            )
        };
        let pre_login = |waits: &dyn Fn()| {
            manager.set_pre_login_access_with(
                true,
                || manager.store.write_scope(),
                || manager.store.scoped_config(),
                || manager.store.scoped_pin(),
                || None,
                |scope, pin| manager.store.save_pin_in_scope(scope, pin),
                |scope, cfg| manager.store.save_config_in_scope(scope, cfg),
                false,
                || true,
                |_| Ok(()),
                || {
                    waits();
                    Ok(None)
                },
            )
        };
        // The timer is dropped because hosting is off, or it turns hosting off.
        for was_on in [false, true] {
            let arm = || {
                ok(manager.set_host_enabled(was_on));
                let deadline = now_unix() + 600;
                manager.set_host_disarm_at(Some(deadline));
                deadline
            };
            let deadline = arm();
            let asked = manager.asked(true.into());
            manager.check_disarm(deadline);
            assert_eq!(manager.config().options.host_disarm_at_unix, None);
            refused(turn_on(asked));
            assert!(!manager.is_enabled());
            assert!(!manager.store.load_config().unwrap().enabled);
            // Asking again works, even if the clock was set back since.
            ok(turn_on(manager.asked(true.into())));
            assert!(manager.is_enabled());

            let deadline = arm();
            refused(pre_login(&|| manager.check_disarm(deadline)));
            assert!(!manager.is_enabled());
            ok(pre_login(&|| ()));
            assert!(manager.is_enabled());
        }

        // A timer that had run out before the request does not refuse it.
        ok(manager.set_host_enabled(false));
        manager.config.lock().unwrap().options.host_disarm_at_unix = Some(now_unix() - 1);
        let asked = manager.asked(true.into());
        manager.check_disarm(now_unix());
        ok(turn_on(asked));
        assert!(manager.is_enabled());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pre_login_does_not_drop_a_timer_that_elapsed_during_the_probe() {
        let (dir, manager) = temp_manager("pre-login-timer");
        let asked = manager.asked(true.into());
        let deadline = asked.at + 600;
        manager.set_host_disarm_at(Some(deadline));
        let stored = manager.store.scoped_config().unwrap();
        let transition = manager.transition.lock().unwrap();
        let complete = |request, now| {
            manager.pre_login_options(request, &transition, stored.as_ref(), None, now)
        };
        assert_eq!(
            complete(asked, deadline - 1).unwrap().host_disarm_at_unix,
            Some(deadline)
        );
        let refused = complete(asked, deadline).unwrap_err();
        assert!(matches!(*refused, Response::Ack { ok: false, .. }));
        // A new press at the deadline is not the request that was waiting.
        let fresh = Asked {
            at: deadline,
            ..asked
        };
        assert_eq!(complete(fresh, deadline).unwrap().host_disarm_at_unix, None);
        drop(transition);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn disarm_retries_the_write_without_spending_the_timer_again() {
        use std::os::windows::fs::OpenOptionsExt;

        for was_on in [false, true] {
            let (dir, manager) = temp_manager("disarm-write-retry");
            if was_on {
                assert_ok(manager.set_host_enabled(true));
            }
            let deadline = now_unix() + 600;
            manager.set_host_disarm_at(Some(deadline));
            let held = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(3)
                .open(dir.join("host_config.json"))
                .unwrap();
            let before = manager.asked(true.into());
            manager.check_disarm(deadline);
            assert!(!manager.is_enabled());
            assert_eq!(manager.store.load_config().unwrap().enabled, was_on);
            let generation = || manager.transition.lock().unwrap().generation;
            let after = generation();
            let shown = on_show(&manager).1.shown;
            let fresh = manager.asked(true.into());
            manager.check_disarm(deadline + 1);
            assert_eq!(generation(), after);
            assert_eq!(on_show(&manager).1.shown, shown);
            drop(held);
            // The supervisor still owes the write even after a clock rollback.
            manager.check_disarm(deadline - 1);
            assert_eq!(generation(), after);
            let saved = manager.store.load_config().unwrap();
            assert!(!saved.enabled);
            assert_eq!(saved.options.host_disarm_at_unix, None);
            let log = manager.store.read_security_log(now_unix()).unwrap();
            assert_eq!(
                log.iter().filter(|e| e.event == "hostDisarmed").count(),
                usize::from(was_on)
            );
            let turn_on = |asked| {
                manager.activate_with(
                    asked,
                    None,
                    || Ok(None),
                    || Ok((SettingsScope::LocalUser, false)),
                    |cfg| manager.store.save_config(cfg),
                )
            };
            assert!(matches!(turn_on(before), Response::Ack { ok: false, .. }));
            assert_ok(turn_on(fresh));
            assert!(manager.is_enabled());
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn replacing_a_disarm_timer_finishes_an_already_stopped_host() {
        use std::os::windows::fs::OpenOptionsExt;

        let deadline = now_unix() + 600;
        for replacement in [None, Some(deadline + 600)] {
            let (dir, manager) = temp_manager("disarm-replace");
            assert_ok(manager.set_host_enabled(true));
            manager.set_host_disarm_at(Some(deadline));
            let held = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(3)
                .open(dir.join("host_config.json"))
                .unwrap();
            manager.check_disarm(deadline);
            assert!(!manager.is_enabled());
            assert!(manager.store.device_reset_pending().unwrap());
            drop(held);

            let Response::HostSnapshot {
                enabled: false,
                host_disarm_at_unix,
                device_access: Some(_),
                ..
            } = manager.set_host_disarm_at(replacement)
            else {
                panic!("the saved stop must release device access");
            };
            assert_eq!(host_disarm_at_unix, replacement);
            manager.check_disarm(deadline + 1);
            let saved = manager.store.load_config().unwrap();
            assert!(!saved.enabled);
            assert_eq!(saved.options.host_disarm_at_unix, replacement);
            assert!(!manager.store.device_reset_pending().unwrap());
            let log = manager.store.read_security_log(now_unix()).unwrap();
            assert_eq!(log.iter().filter(|e| e.event == "hostDisarmed").count(), 1);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_late_disarm_write_does_not_stop_a_new_activation() {
        use std::os::windows::fs::OpenOptionsExt;

        let (dir, manager) = temp_manager("disarm-new-start");
        let deadline = now_unix() + 600;
        manager.set_host_disarm_at(Some(deadline));
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(3)
            .open(dir.join("host_config.json"))
            .unwrap();
        manager.check_disarm(deadline);
        drop(held);

        // The clock went back. The user sees the future deadline and starts
        // hosting before the supervisor has retried the failed write.
        assert_ok(manager.set_host_enabled_with_options(on_show(&manager).1, None));
        manager.check_disarm(deadline - 1);
        assert!(manager.is_enabled());
        manager.check_disarm(deadline);
        assert!(!manager.is_enabled());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn disarm_waits_for_live_session_then_stops_even_after_clock_rollback() {
        use tailnet_desk_protocol::{DesktopKind, ServiceHostSession};
        let (dir, manager) = temp_manager("pending-disarm");
        let deadline = now_unix() + 600;
        manager.set_host_enabled(true);
        manager.set_host_disarm_at(Some(deadline));
        let before = on_show(&manager).1;
        let wait = Duration::from_secs(5);
        let client = attach_test_worker(&manager, wait);
        let stop = &manager.stop_flag;
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                for (command, connected) in [
                    (WorkerCommand::PrepareDisarm, true),
                    (WorkerCommand::GetSnapshot, true),
                    (WorkerCommand::PrepareDisarm, false),
                ] {
                    let req =
                        recv_worker_message::<Envelope<WorkerCommand>>(&client, stop, Some(wait))
                            .unwrap();
                    assert_eq!(req.body, command);
                    let body = WorkerReply::Snapshot(Box::new(WorkerSnapshot {
                        bind_ip: None,
                        port: DEFAULT_PORT,
                        unattended_pin_configured: false,
                        host_fingerprint_sha256: None,
                        allow_uac_control: true,
                        allow_hevc: false,
                        active_session: connected.then(|| ServiceHostSession {
                            session_id: "active".into(),
                            peer_id: "test".into(),
                            peer_name: "PC".into(),
                            peer_ip: "100.64.0.2".into(),
                            state: "connected".into(),
                            view_only: true,
                            active_desktop: DesktopKind::Default,
                            uac_control_active: false,
                            privacy_paused: true,
                            pause: None,
                            host_curtain_active: false,
                            origin_auth_mode: None,
                            otp_verified: false,
                        }),
                        active_network: None,
                        active_dns_suffix: None,
                        pending_approvals: Vec::new(),
                        recent_receives: Vec::new(),
                        not_receiving: None,
                    }));
                    send_worker_message(&client, stop, &Envelope { seq: req.seq, body }, wait)
                        .unwrap();
                }
                let req = recv_worker_message::<Envelope<WorkerCommand>>(&client, stop, Some(wait))
                    .unwrap();
                assert!(matches!(
                    req.body,
                    WorkerCommand::Shutdown {
                        cause: crate::HostStop::Disconnect
                    }
                ));
                let body = WorkerReply::Ack {
                    ok: true,
                    detail: String::new(),
                };
                send_worker_message(&client, stop, &Envelope { seq: req.seq, body }, wait).unwrap();
            });
            manager.check_disarm(deadline);
            assert!(manager.is_enabled());
            let Response::HostSnapshot {
                host_disarm_at_unix: Some(shown),
                options: Some(options),
                state,
                ..
            } = manager.get_host_snapshot()
            else {
                panic!("missing disarm snapshot");
            };
            assert!(shown <= now_unix());
            assert_eq!(options.host_disarm_at_unix, Some(shown));
            assert_ne!(state, before.shown);
            let on = Switch {
                shown: state,
                ..before
            };
            assert_ok(manager.set_host_enabled_with_options(on, None));
            assert_eq!(manager.config().options.host_disarm_at_unix, Some(deadline));
            manager.check_disarm(deadline - 1);
            assert!(!manager.is_enabled());
            assert_eq!(
                manager
                    .store
                    .load_config()
                    .unwrap()
                    .options
                    .host_disarm_at_unix,
                None
            );
            worker.join().unwrap();
        });
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn worker_backoff_paces_short_lived_connections_without_delaying_the_first_restart() {
        let mut retry = WorkerBackoff::default();
        let mut now = Instant::now();
        assert!(retry.before_launch(now).is_zero());
        for millis in [0, 500, 1_000, 2_000, 4_000, 5_000, 5_000] {
            retry.connected(now);
            now += Duration::from_millis(300);
            let delay = Duration::from_millis(millis);
            assert_eq!(retry.before_launch(now), delay);
            // A settings request or listener wake during the cooldown.
            assert_eq!(retry.before_launch(now + delay / 2), delay / 2);
            now += delay;
            assert!(retry.before_launch(now).is_zero());
        }
        retry.connected(now);
        now += WorkerBackoff::STABLE;
        assert!(retry.before_launch(now).is_zero());
        retry.connected(now);
        assert_eq!(retry.before_launch(now), Duration::from_millis(500));
    }

    #[test]
    fn worker_backoff_keeps_launch_failures_separate() {
        let mut retry = WorkerBackoff::default();
        let now = Instant::now();
        for millis in [500, 1_000, 2_000, 4_000, 5_000, 5_000] {
            assert_eq!(retry.launch_failed(), Duration::from_millis(millis));
        }
        retry.connected(now);
        assert!(retry.before_launch(now).is_zero());
        assert_eq!(retry.launch_failed(), Duration::from_millis(500));
        retry.connected(now);
        assert_eq!(retry.before_launch(now), Duration::from_millis(500));
        let late = now + Duration::from_millis(500) + WorkerBackoff::STABLE;
        retry.connected(late);
        assert!(retry.before_launch(late).is_zero());
    }

    #[test]
    fn worker_backoff_survives_locks_but_not_relogin_or_a_console_switch() {
        use windows::Win32::UI::WindowsAndMessaging::{WTS_SESSION_LOCK, WTS_SESSION_UNLOCK};

        let (dir, manager) = temp_manager("worker-console");
        let now = Instant::now();
        let mut retry = manager.lifecycle();
        manager.observe_worker_console(4, &mut retry);
        for next in [4, 5] {
            retry.connected(now);
            assert!(retry.before_launch(now).is_zero());
            retry.connected(now);
            let delay = Duration::from_millis(500);
            assert_eq!(retry.before_launch(now), delay);
            for (event, session) in [
                (WTS_SESSION_LOCK, 4),
                (WTS_SESSION_UNLOCK, 4),
                (WTS_SESSION_LOGON, 9),
            ] {
                manager.record_console_event(event, session, now, 1);
                manager.observe_worker_console(4, &mut retry);
                assert_eq!(retry.before_launch(now), delay);
            }
            if next == 4 {
                manager.record_console_event(WTS_SESSION_LOGON, 4, now, 2);
            }
            manager.observe_worker_console(next, &mut retry);
            assert!(retry.before_launch(now).is_zero());
        }
        drop(retry);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn worker_backoff_is_cleared_by_an_off_on_between_supervisor_checks() {
        let (dir, manager) = temp_manager("worker-restart");
        let enable = || manager.set_enabled_with(true, None, || Ok(None));
        done(enable());
        let now = Instant::now();
        {
            let mut retry = manager.lifecycle();
            retry.connected(now);
            assert!(retry.before_launch(now).is_zero());
            retry.connected(now);
            assert!(!retry.before_launch(now).is_zero());
        }
        done(enable());
        assert!(!manager.lifecycle().before_launch(now).is_zero());
        done(manager.set_enabled_with(false, None, || panic!("stopping")));
        done(enable());
        assert!(manager.lifecycle().before_launch(now).is_zero());
        let _ = std::fs::remove_dir_all(dir);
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
    fn a_starting_worker_gives_way_to_off_at_once_and_to_settings_after_a_while() {
        let (dir, manager) = temp_manager("start-cancel");
        manager.config.lock().unwrap().enabled = true;
        // Nobody connects to this pipe, like a worker that hangs while it starts.
        let hang = |started: Instant, limit: Duration, request: &(dyn Fn() -> Response + Sync)| {
            let name = worker_pipe_name(&random_nonce_hex().unwrap()).unwrap();
            let pipe = create_worker_pipe(&name, "D:P(A;;GA;;;OW)").unwrap();
            let guard = manager.lifecycle();
            // The grace counts from `started`, which is a while ago on a busy PC.
            let begun = if started.elapsed() < START_GRACE {
                started
            } else {
                Instant::now()
            };
            std::thread::scope(|scope| {
                let request = scope.spawn(request);
                while manager.lifecycle_waiting.load(Ordering::Acquire) == 0 {
                    std::thread::yield_now();
                }
                let start = manager.start_worker(started, &AtomicBool::new(false), |cancelled| {
                    accept_worker_pipe_unless(&pipe, None, None, cancelled, limit)
                });
                assert!(start.is_err());
                let waited = begun.elapsed();
                drop(guard);
                assert!(matches!(
                    request.join().unwrap(),
                    Response::Ack { ok: true, .. }
                ));
                waited
            })
        };

        let long = Duration::from_secs(10);
        let options = || manager.set_host_options(ServiceHostOptions::default());
        let waited = hang(Instant::now(), long, &options);
        assert!(waited >= START_GRACE, "a normal start is left alone");
        assert!(waited < Duration::from_secs(8));

        // Settings that keep coming do not keep a slow worker from starting.
        let long_ago = Instant::now() - START_GRACE;
        let limit = Duration::from_secs(1);
        assert!(hang(long_ago, limit, &options) < limit);
        assert!(hang(long_ago, limit, &options) >= limit, "its full time");
        assert!(hang(long_ago, limit, &options) < limit, "the row is over");
        assert!(hang(long_ago, limit, &options) < limit);

        let off = || manager.set_host_enabled(false);
        let waited = hang(Instant::now(), long, &off);
        assert!(waited < START_GRACE, "off does not wait");
        assert!(!manager.is_enabled());
        let ended = manager.start_worker(long_ago, &AtomicBool::new(true), |cancelled| {
            assert!(cancelled(), "nor does the end of the service");
            Err::<(), _>(ServiceError::AccessDenied(String::new()))
        });
        assert!(ended.is_err());

        manager
            .start_worker(long_ago, &AtomicBool::new(false), |cancelled| {
                assert!(!cancelled(), "nobody waits any more");
                Ok(())
            })
            .unwrap();
        assert_eq!(manager.cut_starts.load(Ordering::Acquire), 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_old_tailscale_state_is_answered_at_once_and_renewed_behind() {
        use TailscaleUnattendedState::{Disabled, Enabled, Unavailable};
        let (dir, mut manager) = temp_manager("tailscale-state");
        manager.store = HostStore::for_dir(dir.clone(), true);
        let now = Instant::now();
        let old = now + TAILSCALE_UNATTENDED_CACHE_TTL * 2;
        // Nothing is known at first, and later something that is too old.
        for (at, known, next) in [(now, Unavailable, Enabled), (old, Enabled, Disabled)] {
            let (release, held) = std::sync::mpsc::channel::<()>();
            let slow = move || {
                let _ = held.recv();
                next
            };
            assert_eq!(manager.last_tailscale_unattended(at, slow), known);
            // One renewal at a time.
            let again = manager.last_tailscale_unattended(at, || panic!("second probe"));
            assert_eq!(again, known);
            release.send(()).unwrap();
            let end = Instant::now() + Duration::from_secs(10);
            while manager
                .tailscale_unattended
                .refreshing
                .load(Ordering::Acquire)
            {
                assert!(Instant::now() < end);
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(manager.last_tailscale_unattended(now, move || known), next);
        }
        // Whoever asks for a new state waits for it.
        let later = now + TAILSCALE_UNATTENDED_CACHE_TTL;
        manager.invalidate_tailscale_unattended_cache();
        let asked = manager.cached_tailscale_unattended_with(true, later, || Enabled);
        assert_eq!(asked, Enabled);
        // A change during a probe is not hidden by its older result.
        let cache = manager.tailscale_unattended.clone();
        cache.refresh(Duration::ZERO, || {
            manager.invalidate_tailscale_unattended_cache();
            Enabled
        });
        assert!(cache.last().is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_view_only_limit_of_another_tailnet_is_not_said_to_be_lifted() {
        let (dir, manager) = temp_manager("view-only-elsewhere");
        let set = |network: &str, on| {
            manager.answer(&Request::SetPeerViewOnly {
                network: network.into(),
                peer_id: "peer".into(),
                peer_name: "OFFICE".into(),
                peer_ip: "100.64.1.2".into(),
                view_only_only: on,
            })
        };
        let failed = |reply| matches!(reply, Response::Error { .. });
        assert!(!failed(set("one.ts.net", true)));
        // The bridge maps only this exact refusal to [td:peer.viewOnlyKept].
        assert!(matches!(
            set("two.ts.net", false),
            Response::Error { code: ErrorCode::Internal, message }
                if message == "The view-only limit belongs to another tailnet"
        ));
        assert!(manager.store.peer_view_only("one.ts.net", "peer").unwrap());
        // One of its own goes, and only that one.
        assert!(!failed(set("two.ts.net", true)));
        assert!(!failed(set("two.ts.net", false)));
        assert!(manager.store.peer_view_only("one.ts.net", "peer").unwrap());
        assert!(!failed(set("one.ts.net", false)));
        assert!(
            !failed(set("one.ts.net", false)),
            "nothing is left to be lifted"
        );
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
        crate::worker_ipc::accept_worker_pipe(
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
            seen_session: None,
            consecutive_failures: 1,
            seq: 1,
        });
        client
    }

    #[test]
    fn the_start_of_a_worker_uses_up_a_waiting_wake() {
        let (dir, manager) = temp_manager("wake-at-start");
        let waiting = || manager.pending_listener_wake.load(Ordering::Acquire);
        let none = || {
            manager
                .pending_listener_wake
                .store(false, Ordering::Release)
        };
        let start = |launched: bool, wakes: bool| {
            manager.start_worker(Instant::now(), &AtomicBool::new(false), |_| {
                if wakes {
                    manager.request_listener_wake();
                }
                launched
                    .then_some(())
                    .ok_or_else(|| ServiceError::PipeIo("no worker".into()))
            })
        };
        // Every start of the service asks for one.
        manager.request_listener_wake();
        start(false, false).unwrap_err();
        assert!(waiting(), "the next start still needs it");
        start(true, false).unwrap();
        assert!(!waiting());

        // The network or the session changes while the worker starts.
        for launched in [true, false] {
            none();
            assert_eq!(start(launched, true).is_ok(), launched);
            assert!(waiting(), "{launched}");
        }
        start(true, true).unwrap();
        assert!(waiting(), "only the earlier one is used up");

        // One that comes later is sent, and again if there is no answer.
        let _silent = attach_test_worker(&manager, Duration::from_secs(3));
        manager.request_listener_wake();
        manager.forward_listener_wake();
        assert!(waiting());
        drop(manager);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Answers one command like a worker does.
    fn answer_one(manager: &HostManager, pipe: &File) {
        let wait = Duration::from_secs(5);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let stop = AtomicBool::new(false);
                loop {
                    let Envelope { seq, body } =
                        recv_worker_message::<Envelope<WorkerCommand>>(pipe, &stop, Some(wait))
                            .unwrap();
                    let last = body == WorkerCommand::WakeListener;
                    let body = WorkerReply::Ack {
                        ok: true,
                        detail: String::new(),
                    };
                    send_worker_message(pipe, &stop, &Envelope { seq, body }, wait).unwrap();
                    if last {
                        break;
                    }
                }
            });
            let answer = manager.worker_exchange(&WorkerCommand::WakeListener, wait);
            assert!(answer.is_some());
        });
    }

    #[test]
    fn a_session_command_without_an_answer_is_not_reported_as_no_session() {
        use windows::Win32::System::Threading::SetEvent;
        let (dir, manager) = temp_manager("no-answer");
        let wait = Duration::from_secs(5);
        let pipe = attach_test_worker(&manager, Duration::from_secs(3));
        let read = || {
            let stop = AtomicBool::new(false);
            recv_worker_message::<Envelope<WorkerCommand>>(&pipe, &stop, Some(wait))
                .unwrap()
                .body
        };
        let see = |id: Option<&str>| {
            let mut worker = manager.worker.lock().unwrap();
            let worker = worker.as_mut().unwrap();
            worker.consecutive_failures = 0;
            worker.seen_session = id.map(str::to_owned);
        };
        let unknown = |reply: Response| {
            matches!(reply, Response::Error { ref message, .. }
                if message == "host worker did not answer")
        };

        see(Some("seen"));
        assert!(unknown(manager.respond_approval("req", true, false)));
        assert!(
            matches!(read(), WorkerCommand::RespondApproval { expires: Some(end), .. }
            if end.wrapping_sub(worker_ticks()) as i32 <= 0)
        );
        assert!(unknown(manager.respond_approval("req", false, false)));
        assert!(matches!(
            read(),
            WorkerCommand::RespondApproval { expires: None, .. }
        ));
        see(Some("seen"));
        assert!(unknown(manager.disconnect_host_session(None)));
        let session_id = "seen".to_owned();
        assert_eq!(read(), WorkerCommand::Disconnect { session_id });
        for paused in [true, false] {
            assert!(unknown(manager.set_host_privacy_paused(paused, None, None)));
            let session_id = (!paused).then(|| "seen".to_owned());
            let command = read();
            let WorkerCommand::SetPrivacyPaused { expires, .. } = command else {
                panic!("unexpected {command:?}");
            };
            let sent = WorkerCommand::SetPrivacyPaused {
                paused,
                session_id,
                pause: None,
                expires,
            };
            assert_eq!(command, sent);
            // The user has been told that nobody knows, and by then it is over.
            assert_eq!(expires.is_none(), paused);
            assert!(expires.is_none_or(|end| end.wrapping_sub(worker_ticks()) as i32 <= 0));
            see(Some("seen"));
        }

        // The app says which one it showed. Another one was seen since.
        assert!(unknown(manager.disconnect_host_session(Some("shown"))));
        let session_id = "shown".to_owned();
        assert_eq!(read(), WorkerCommand::Disconnect { session_id });
        see(None);
        assert!(unknown(manager.set_host_privacy_paused(
            false,
            Some("shown"),
            Some(7)
        )));
        assert!(matches!(
            read(),
            WorkerCommand::SetPrivacyPaused {
                paused: false,
                session_id: Some(id),
                pause: Some(7),
                expires: Some(_),
            } if id == "shown"
        ));

        // Nothing was seen yet, so the worker is asked first.
        see(None);
        assert!(unknown(manager.disconnect_host_session(None)));
        assert_eq!(read(), WorkerCommand::GetSnapshot);

        // Without a worker there is no session, and no request either.
        {
            let worker = manager.worker.lock().unwrap();
            // SAFETY: This is the owned test event, never a real process.
            unsafe { SetEvent(raw_handle(&worker.as_ref().unwrap().process)).unwrap() };
        }
        for reply in [
            manager.respond_approval("req", true, false),
            manager.disconnect_host_session(None),
            manager.set_host_privacy_paused(true, None, None),
        ] {
            assert!(matches!(reply, Response::Ack { ok: false, .. }));
        }
        drop(manager);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn uac_control_stays_off_if_only_its_registry_value_was_deleted() {
        let _console = store::simulated::Service::start(Some(SettingsScope::Console([1; 32])));
        let stop = AtomicBool::new(false);
        let restart = |tag: &str, stored: Option<(bool, bool, Option<bool>)>| {
            let (dir, manager) = temp_manager(tag);
            if let Some((allow, pre_login, before_pre_login)) = stored {
                let mut cfg = HostConfig {
                    pre_login_access_enabled: pre_login,
                    pre_login_prev_uac: before_pre_login,
                    ..HostConfig::default()
                };
                cfg.options.allow_uac_control = allow;
                let store = &manager.store;
                store
                    .save_config_in_scope(SettingsScope::Admin, &cfg)
                    .unwrap();
            }
            (dir, HostManager::new(manager.store.clone()))
        };
        // The registry, the stored choice, whether pre-login access is on, the choice before
        // it, the registry when the worker starts.
        for (value, stored, after) in [
            (None, Some((false, false, None)), Some(0)),
            (None, Some((true, false, None)), None),
            (None, None, Some(0)),
            (None, Some((true, true, Some(false))), None),
            (None, Some((true, true, Some(true))), None),
            // Turned off while pre-login access was on.
            (None, Some((false, true, Some(false))), Some(0)),
            // A recovery turned pre-login access off, but could not write the registry.
            (None, Some((false, false, Some(false))), Some(0)),
            (Some(1), Some((false, false, None)), Some(1)),
            (Some(0), Some((true, false, None)), Some(0)),
        ] {
            let registry = store::simulated::UacControl::start(value);
            let (dir, manager) = restart("uac-deleted", stored);
            let seen = manager.start_worker(Instant::now(), &stop, |_| Ok(registry.value()));
            assert_eq!(seen.unwrap(), after, "{value:?} {stored:?}");
            assert_eq!(manager.allow_uac_control(), after != Some(0));
            let _ = std::fs::remove_dir_all(dir);
        }

        // Nothing starts before it is written.
        let registry = store::simulated::UacControl::start(None);
        let (dir, manager) = restart("uac-read-only", Some((false, false, None)));
        registry.read_only(true);
        let start = || manager.start_worker(Instant::now(), &stop, |_| Ok(()));
        assert!(start().is_err());
        // Until then it is off all the same, and stays off when something else is changed.
        assert!(!manager.allow_uac_control());
        let Response::HostSnapshot {
            allow_uac_control: false,
            options: Some(mut options),
            ..
        } = manager.get_host_snapshot()
        else {
            panic!("it is on show as on")
        };
        assert!(!options.allow_uac_control);
        options.allow_hevc = true;
        let reply = SettingsScope::Admin.with_request(|| manager.set_host_options(*options));
        assert!(matches!(reply, Response::Ack { ok: true, .. }), "{reply:?}");
        let saved = manager.store.load_config().unwrap().options;
        assert!(saved.allow_hevc && !saved.allow_uac_control);
        assert!(start().is_err());
        registry.read_only(false);
        start().unwrap();
        assert_eq!(registry.value(), Some(0));
        let _ = std::fs::remove_dir_all(dir);

        // A read that fails does not tell whether the value is there.
        let registry = store::simulated::UacControl::start(None);
        let (dir, manager) = restart("uac-unreadable", Some((false, false, None)));
        registry.unreadable(true);
        let start = || manager.start_worker(Instant::now(), &stop, |_| Ok(()));
        assert!(start().is_err());
        assert!(!manager.allow_uac_control());
        registry.unreadable(false);
        start().unwrap();
        assert_eq!(registry.value(), Some(0));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn damaged_settings_keep_hosting_off_only_until_they_are_recovered() {
        let _console = store::simulated::Service::start(Some(SettingsScope::Console([1; 32])));
        let _registry = store::simulated::UacControl::start(None);
        let (dir, manager) = temp_manager("uac-damaged");
        std::fs::write(dir.join("host_config.json"), b"damaged").unwrap();
        let manager = HostManager::new(manager.store.clone());
        let stop = AtomicBool::new(false);
        let start = || manager.start_worker(Instant::now(), &stop, |_| Ok(()));
        // The supervisor does not even try, so nothing is told about a failed start.
        assert!(!manager.is_enabled());
        assert!(start().is_err());
        assert!(!manager.allow_uac_control(), "nobody knows the choice");
        SettingsScope::Admin
            .with_request(|| manager.recover_settings_protection(false))
            .unwrap();
        start().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_worker_that_cannot_be_started_is_told_until_one_runs() {
        let (dir, manager) = temp_manager("start-failed");
        let told = || match manager.get_host_snapshot() {
            Response::HostSnapshot { not_receiving, .. } => not_receiving,
            other => panic!("{other:?}"),
        };
        let stop = AtomicBool::new(false);
        let start = |works: bool| {
            let answer = manager.start_worker(Instant::now(), &stop, |_| {
                works
                    .then_some(())
                    .ok_or_else(|| ServiceError::Win32("no program".into()))
            });
            assert_eq!(answer.is_ok(), works);
        };
        manager.config().enabled = true;
        assert_eq!(told(), None, "not tried yet");
        start(false);
        assert_eq!(told(), Some(HostNotReceiving::Worker));
        manager.config().enabled = false;
        assert_eq!(told(), None, "off");
        manager.config().enabled = true;
        // One that only gives way changes nothing.
        stop.store(true, Ordering::Release);
        start(false);
        assert_eq!(told(), Some(HostNotReceiving::Worker));
        stop.store(false, Ordering::Release);
        start(true);
        assert_eq!(told(), None);
        stop.store(true, Ordering::Release);
        start(false);
        assert_eq!(told(), None);
        stop.store(false, Ordering::Release);
        start(false);
        // It is there, so this is about another one.
        drop(attach_test_worker(&manager, Duration::from_secs(3)));
        assert_eq!(told(), None);
        drop(manager);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_change_that_waited_until_its_caller_gave_up_is_not_made() {
        let (dir, manager) = temp_manager("gave-up-waiting");
        let edited = ServiceHostOptions {
            cleanup_temp_vdd_on_disconnect: true,
            ..Default::default()
        };
        assert_ne!(edited, ServiceHostOptions::default());
        let (gone, waits) = (std::sync::Arc::new(AtomicBool::new(false)), true);
        let guard = manager.lifecycle();
        let reply = std::thread::scope(|scope| {
            let request = scope.spawn(|| {
                let gone = gone.clone();
                crate::caller::while_asked(
                    move || waits && !gone.load(Ordering::Acquire),
                    || manager.set_host_options(edited.clone()),
                )
            });
            while manager.lifecycle_waiting.load(Ordering::Acquire) == 0 {
                std::thread::yield_now();
            }
            gone.store(true, Ordering::Release);
            drop(guard);
            request.join().unwrap()
        });
        assert!(matches!(reply, Response::Error { .. }));
        let now = || manager.store.load_config().unwrap().options;
        assert_ne!(now(), edited);
        assert_ne!(manager.config().options, edited);
        assert!(matches!(
            manager.set_host_options(edited.clone()),
            Response::Ack { ok: true, .. }
        ));
        assert_eq!(now(), edited);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_change_that_only_takes_access_away_is_stored_without_a_waiting_caller() {
        let (dir, manager) = temp_manager("late-but-stricter");
        let late = |change: &dyn Fn() -> bool| crate::caller::while_asked(|| false, change);
        let ok = |reply: Response| !matches!(reply, Response::Error { .. });
        let start = ServiceHostOptions {
            share_clipboard_to_viewer: true,
            allow_host_curtain: true,
            allow_remote_vdd_control: false,
            auto_lock_on_disconnect: false,
            host_disarm_at_unix: None,
            ..Default::default()
        };
        let options = |change: &dyn Fn(&mut ServiceHostOptions)| {
            let mut next = manager.config().options.clone();
            change(&mut next);
            ok(manager.set_host_options(next))
        };
        let stored = || manager.store.load_config().unwrap().options;
        assert!(ok(manager.set_host_options(start)));

        // Each only takes something away.
        assert!(late(&|| options(&|o| o.share_clipboard_to_viewer = false)));
        assert!(!stored().share_clipboard_to_viewer);
        let end = now_unix() + 7200;
        assert!(late(&|| options(&|o| o.host_disarm_at_unix = Some(end))));
        assert!(late(&|| ok(manager.set_host_disarm_at(Some(end - 60)))));
        assert_eq!(stored().host_disarm_at_unix, Some(end - 60));
        assert!(late(&|| ok(manager.set_allow_host_curtain(false))));
        assert!(late(&|| ok(manager.set_auto_lock_on_disconnect(true))));
        assert!(!stored().allow_host_curtain && stored().auto_lock_on_disconnect);

        // Each gives something, or gives and takes.
        let before = stored();
        assert!(!late(&|| ok(manager.set_host_disarm_at(Some(end)))));
        assert!(!late(&|| ok(manager.set_host_disarm_at(None))));
        assert!(!late(&|| ok(manager.set_allow_host_curtain(true))));
        assert!(!late(&|| ok(manager.set_auto_lock_on_disconnect(false))));
        assert!(!late(&|| options(&|o| o.share_clipboard_to_viewer = true)));
        assert!(!late(&|| options(&|o| {
            o.host_disarm_at_unix = Some(end - 120);
            o.allow_host_curtain = true;
        })));
        assert_eq!(stored(), before);
        assert_eq!(manager.config().options, before);

        use DefaultInboundPolicy::{AllowAll, AllowlistOnly};
        let default = || manager.store.default_inbound_policy().unwrap();
        let set_default = |policy| late(&|| ok(manager.set_default_inbound_policy(policy)));
        assert!(set_default(AllowlistOnly));
        assert_eq!(default(), AllowlistOnly);
        assert!(!set_default(AllowAll));
        assert_eq!(default(), AllowlistOnly);

        use PeerInboundPolicy::{AlwaysApprove, Trusted};
        let set_peer = |policy| {
            late(&|| ok(manager.set_peer_inbound_policy("net", "peer", "pc", "100.64.0.9", policy)))
        };
        assert!(set_peer(AlwaysApprove));
        assert!(!set_peer(Trusted));

        let protection = || manager.store.settings_enforcement().unwrap().policy;
        let protect = |remote| {
            late(&|| {
                let revision = protection().revision;
                manager
                    .set_settings_protection(
                        revision,
                        remote,
                        LocalSettingsAuth::Off,
                        &manager
                            .authorize_settings_request(&Request::GetSettingsProtection)
                            .unwrap(),
                    )
                    .is_ok()
            })
        };
        assert!(protect(RemoteSettingsAccess::PausedOrLocalOnly));
        assert!(!protect(RemoteSettingsAccess::AllowAll));
        assert_eq!(protection().remote, RemoteSettingsAccess::PausedOrLocalOnly);
        drop(manager);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_recovery_whose_caller_gave_up_does_not_begin_but_one_that_has_begun_goes_on() {
        let (dir, manager) = temp_manager("late-recovery");
        let pin = tailnet_desk_tailnet::PinCredential::from_pin("849271").unwrap();
        manager.store.save_pin(&pin).unwrap();
        let asked = std::rc::Rc::new(Cell::new(0));
        let recover = |answers: u32| {
            let count = asked.clone();
            count.set(0);
            crate::caller::while_asked(
                move || {
                    count.set(count.get() + 1);
                    count.get() <= answers
                },
                || manager.recover_settings_protection(true),
            )
        };
        assert!(recover(0).is_err());
        assert!(manager.store.has_pin());
        assert_eq!(asked.get(), 1, "nothing was tried");
        assert!(manager.store.load_config().is_err() || !dir.join("host_config.json").exists());
        // It gives up right after the first step.
        recover(1).unwrap();
        assert!(!manager.store.has_pin());
        drop(manager);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn options_that_were_refused_never_stay_in_the_file() {
        // What fails: the policy, the file, or the file and then the way back too.
        for (failing, restored) in [(0, true), (1, true), (2, false)] {
            let (dir, manager) = temp_manager("no-way-back");
            let original = manager.config().clone();
            let next = ServiceHostOptions {
                allow_uac_control: !original.options.allow_uac_control,
                share_clipboard_to_viewer: !original.options.share_clipboard_to_viewer,
                ..original.options.clone()
            };
            let refused = || Err(ServiceError::AccessDenied("held".into()));
            manager.store.save_config(&original).unwrap();
            let (mut saves, mut policies) = (0, Vec::new());
            let reply = manager.set_host_options_with_policy(
                next.clone(),
                || manager.store.write_scope(),
                || Ok(None),
                |_, config| {
                    saves += 1;
                    if failing > 0 || saves > 1 {
                        return refused();
                    }
                    manager.store.save_config(config)
                },
                true,
                |allow| {
                    policies.push(allow);
                    if failing == 0 || policies.len() == failing {
                        return refused();
                    }
                    Ok(())
                },
            );
            let Response::Error { message, .. } = reply else {
                panic!("expected an error");
            };
            assert_eq!(!restored, message.contains("could not be restored"));
            // Neither this worker nor the next one gets any of it.
            assert_eq!(*manager.config(), original);
            assert_eq!(manager.store.load_config().unwrap(), original);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn uac_control_goes_on_only_after_the_rest_was_taken_away() {
        let (on, off) = (true, false);
        let wide = ServiceHostOptions {
            share_clipboard_to_viewer: on,
            allow_remote_vdd_control: on,
            allow_host_curtain: on,
            allow_ghost_pointer: on,
            host_disarm_at_unix: None,
            auto_lock_on_disconnect: off,
            ..Default::default()
        };
        // What the change takes away, besides turning UAC control on.
        let takes: [fn(&mut ServiceHostOptions); 6] = [
            |o| o.share_clipboard_to_viewer = false,
            |o| o.allow_remote_vdd_control = false,
            |o| o.allow_host_curtain = false,
            |o| o.allow_ghost_pointer = false,
            |o| o.auto_lock_on_disconnect = true,
            |o| o.host_disarm_at_unix = Some(4_000_000_000),
        ];
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Fails {
            Nothing,
            FirstFile,
            Worker,
            Caller,
            Policy,
            LastFile,
        }
        use Fails::*;
        for (fails, take) in [Nothing, FirstFile, Worker, Caller, Policy, LastFile]
            .into_iter()
            .flat_map(|fails| takes.map(|take| (fails, take)))
        {
            let (dir, manager) = temp_manager("uac-last");
            {
                let mut cfg = manager.config();
                cfg.options = wide.clone();
                cfg.pre_login_prev_uac = Some(off);
                manager.store.save_config(&cfg).unwrap();
            }
            let mut both = wide.clone();
            take(&mut both);
            let next = ServiceHostOptions {
                allow_uac_control: on,
                // This goes with the rest, not with what is taken away.
                allow_hevc: on,
                ..both.clone()
            };
            let in_file = || manager.store.load_config().unwrap().options;
            let worker = crate::host_worker::WorkerState::new(manager.store.clone());
            let in_worker = || worker.options();
            let pipe = attach_test_worker(&manager, Duration::from_secs(3));
            let (waits, over) = (Arc::new(AtomicBool::new(true)), AtomicBool::new(false));
            let (mut saves, mut policy) = (0, off);
            let reply = std::thread::scope(|scope| {
                scope.spawn(|| {
                    let wait = Duration::from_millis(50);
                    while !over.load(Ordering::Acquire) {
                        let Ok(Envelope { seq, body }) =
                            recv_worker_message(&pipe, &over, Some(wait))
                        else {
                            continue;
                        };
                        // Asked for the session first, to judge the request.
                        let judging = body == WorkerCommand::GetSnapshot;
                        let body = if fails == Worker && !judging {
                            WorkerReply::Ack {
                                ok: false,
                                detail: String::new(),
                            }
                        } else {
                            worker.handle_command(body).0
                        };
                        if fails == Caller && !judging {
                            waits.store(false, Ordering::Release);
                        }
                        let _ = send_worker_message(
                            &pipe,
                            &over,
                            &Envelope { seq, body },
                            Duration::from_secs(3),
                        );
                    }
                });
                // Also when an assertion fails, or the worker would never end.
                struct Over<'a>(&'a AtomicBool);
                impl Drop for Over<'_> {
                    fn drop(&mut self) {
                        self.0.store(true, Ordering::Release);
                    }
                }
                let _over = Over(&over);
                let asked = waits.clone();
                crate::caller::while_asked(
                    move || asked.load(Ordering::Acquire),
                    || {
                        manager.set_host_options_with_policy(
                            next.clone(),
                            || manager.store.write_scope(),
                            || Ok(None),
                            |_, config| {
                                saves += 1;
                                if (fails, saves) == (FirstFile, 1)
                                    || (fails, saves) == (LastFile, 2)
                                {
                                    return Err(ServiceError::AccessDenied("held".into()));
                                }
                                manager.store.save_config(config)
                            },
                            true,
                            |allow| {
                                if allow {
                                    assert_eq!(in_file(), both, "{fails:?}");
                                    assert_eq!(in_worker(), both, "{fails:?}");
                                }
                                if fails == Policy {
                                    return Err(ServiceError::AccessDenied("held".into()));
                                }
                                policy = allow;
                                Ok(())
                            },
                        )
                    },
                )
            });
            let done = matches!(reply, Response::Ack { ok: true, .. });
            assert_eq!(done, fails == Nothing, "{reply:?}");
            assert_eq!(policy, done, "{fails:?}");
            let expected = match fails {
                Nothing => &next,
                FirstFile => &wide,
                _ => &both,
            };
            assert_eq!(in_file(), *expected, "{fails:?}");
            assert_eq!(manager.config().options, *expected, "{fails:?}");
            assert_eq!(manager.config().pre_login_prev_uac, Some(done));
            if fails != Worker {
                assert_eq!(in_worker(), *expected, "{fails:?}");
            }
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_worker_that_gave_up_is_replaced_by_one_that_serves() {
        use windows::Win32::System::Threading::SetEvent;
        let (dir, manager) = temp_manager("gave-up");
        let _gone = attach_test_worker(&manager, Duration::from_secs(3));
        {
            let worker = manager.worker.lock().unwrap();
            // SAFETY: This is the owned test event, never a real process.
            unsafe { SetEvent(raw_handle(&worker.as_ref().unwrap().process)).unwrap() };
        }
        manager.request_listener_wake();
        manager.forward_listener_wake();
        assert!(manager.worker_gone());
        let pipe = attach_test_worker(&manager, Duration::from_secs(3));
        answer_one(&manager, &pipe);
        drop(manager);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn worker_exit_budget_covers_late_displays_but_not_a_silent_live_console() {
        use crate::host_worker::{
            DISPLAY_CLEANUP_AT_EXIT, PENDING_VDD_AT_EXIT, SHUTDOWN_PENDING_VDD,
        };

        let normal = WorkerReply::Ack {
            ok: true,
            detail: "shutting down".into(),
        };
        let adding = WorkerReply::Ack {
            ok: true,
            detail: SHUTDOWN_PENDING_VDD.into(),
        };
        let silent = worker_exit_wait(None, false);
        let ordinary = worker_exit_wait(Some(&normal), false);
        let pending = worker_exit_wait(Some(&adding), false);
        assert!(ordinary >= silent + DISPLAY_CLEANUP_AT_EXIT);
        assert!(pending >= silent + PENDING_VDD_AT_EXIT);
        assert!(pending > ordinary);
        assert_eq!(worker_exit_wait(None, true), pending);
        assert!(pending + Duration::from_secs(1) < crate::manage::scm::SCM_STOP_TIMEOUT);
    }

    #[test]
    fn service_exit_delivers_shutdown_over_the_pipe_even_with_the_stop_flag_set() {
        use crate::{host_worker::WorkerState, HostStop};
        use windows::Win32::System::Threading::SetEvent;

        for (enabled, cause) in [(true, HostStop::Restart), (false, HostStop::Disconnect)] {
            let (dir, manager) = temp_manager("service-stop");
            manager.config.lock().unwrap().enabled = enabled;
            let state = WorkerState::new(manager.store.clone());
            let probe = state.breaker().begin_gpu_attempt("hevc", 7).unwrap();
            let wait = Duration::from_secs(3);
            let pipe = attach_test_worker(&manager, wait);
            let process = manager
                .worker
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .process
                .try_clone()
                .unwrap();
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    let running = AtomicBool::new(false);
                    let received: Envelope<WorkerCommand> =
                        recv_worker_message(&pipe, &running, Some(wait)).unwrap();
                    assert!(manager.stop_flag.load(Ordering::Acquire));
                    assert_eq!(received.body, WorkerCommand::Shutdown { cause });
                    let (body, exit) = state.handle_command(received.body);
                    assert!(exit && state.breaker().state_snapshot().in_flight.is_none());
                    send_worker_message(
                        &pipe,
                        &running,
                        &Envelope {
                            seq: received.seq,
                            body,
                        },
                        wait,
                    )
                    .unwrap();
                    // SAFETY: This is the owned, duplicated test event, never a real process.
                    unsafe { SetEvent(raw_handle(&process)).unwrap() };
                });
                manager.stop_for_service_exit();
            });
            assert!(manager.worker.lock().unwrap().is_none());
            drop(probe);
            let reopened = WorkerState::new(manager.store.clone());
            assert_eq!(reopened.breaker().status().consecutive_failures, 0);
            let _ = std::fs::remove_dir_all(dir);
        }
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
            manager.asked(true.into()),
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

    fn assert_unauthorized_reason(reply: Response, reason: &str) {
        assert!(
            matches!(
                &reply,
                Response::Error { code: ErrorCode::Unauthorized, message } if message == reason
            ),
            "{reply:?}"
        );
    }

    #[test]
    fn admin_activation_replaces_console_options_and_syncs_live_worker() {
        let (dir, manager) = temp_manager("takeover");
        let a = Console([1; 32]);
        let b = Console([2; 32]);
        let old = HostConfig {
            enabled: true,
            pre_login_access_enabled: false,
            pre_login_origin: None,
            pre_login_prev_uac: None,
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
                    retry_hevc: false,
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
    fn admin_activation_without_initial_options_keeps_the_existing_ones() {
        let (dir, manager) = temp_manager("takeover-kept");
        let strict = ServiceHostOptions {
            share_clipboard_to_viewer: false,
            auto_lock_on_disconnect: true,
            host_disarm_at_unix: Some(now_unix() + 3600),
            ..store::default_host_options()
        };
        manager.config.lock().unwrap().options = strict.clone();
        let a = Console([1; 32]);
        let result = Admin.with_request(|| activate_system(&manager, a, || Some(a), None, || {}));
        assert!(matches!(result, Response::Ack { ok: true, .. }));
        assert_eq!(manager.store.load_config().unwrap().options, strict);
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

        // Options default to UAC/clipboard sharing OFF and persist explicit opt-in across reload.
        assert!(!mgr.allow_uac_control());
        assert!(!mgr.config().options.share_clipboard_to_viewer);
        assert!(matches!(
            mgr.get_host_snapshot(),
            Response::HostSnapshot {
                allow_uac_control: false,
                allow_hevc: false,
                ..
            }
        ));
        let opts = ServiceHostOptions {
            share_clipboard_to_viewer: true,
            auto_create_vdd_on_headless: true,
            allow_remote_vdd_control: true,
            cleanup_temp_vdd_on_disconnect: true,
            allow_uac_control: true,
            allow_host_curtain: true,
            allow_hevc: true,
            ..ServiceHostOptions::default()
        };
        assert!(matches!(
            mgr.set_host_options(opts.clone()),
            Response::Ack { ok: true, .. }
        ));
        assert!(mgr.allow_uac_control());
        assert!(matches!(
            mgr.get_host_snapshot(),
            Response::HostSnapshot {
                allow_uac_control: true,
                allow_host_curtain: true,
                allow_hevc: true,
                ..
            }
        ));
        assert!(matches!(
            mgr.set_host_enabled(true),
            Response::Ack { ok: true, .. }
        ));

        let reloaded = HostManager::new(HostStore::for_dir(dir.clone(), false));
        assert_eq!(reloaded.store().load_config().unwrap().options, opts);
        assert!(reloaded.allow_uac_control());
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
            reloaded.disconnect_host_session(None),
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
            tags: Vec::new(),
            tags_verified: true,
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

        // Losing trust by clearing a stale network must evict and revoke on
        // the original tailnet too, not just on the one in the request.
        done(mgr.set_peer_inbound_policy(
            "example.test",
            "viewer",
            "Example",
            "100.64.1.2",
            PeerInboundPolicy::Trusted,
        ));
        done(mgr.set_default_inbound_policy(DefaultInboundPolicy::AllowlistOnly));
        let before_clear = grant();
        let seen = capture_commands(&mgr, || {
            done(mgr.set_peer_inbound_policy(
                "stale.test",
                "viewer",
                "",
                "",
                PeerInboundPolicy::Default,
            ));
        });
        assert_eq!(
            seen,
            [WorkerCommand::EnforcePeerPolicy {
                network: String::new(),
                peer_id: "viewer".into(),
                policy: EffectiveInboundPolicy::Blocked,
            }]
        );
        assert!(!before_clear.permits_resume(now));
        assert!(mgr.store.device_access(now).unwrap().devices.is_empty());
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
            pre_login_access_enabled: false,
            pre_login_origin: None,
            pre_login_prev_uac: None,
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
            allow_hevc: true,
            ..ServiceHostOptions::default()
        };
        let system_probe = HostStore::for_dir(PathBuf::new(), true);

        // 1. Missing REQUEST_SCOPE on a system store fails closed with Unauthorized.
        let before_opts = mgr.config.lock().unwrap().options.clone();
        let missing = mgr.set_host_options_with(
            updated_opts.clone(),
            || system_probe.write_scope(),
            || Ok(Some(admin)),
            |_, _| panic!("missing principal must never reach save"),
        );
        assert!(matches!(
            missing,
            Response::Error {
                code: ErrorCode::Unauthorized,
                ..
            }
        ));
        assert_eq!(mgr.config.lock().unwrap().options, before_opts);

        // 2. An unchecked replacement of an Admin host must be rejected.
        let console_on_admin = console_a.with_request(|| {
            mgr.set_host_options_with(
                updated_opts.clone(),
                || system_probe.write_scope(),
                || Ok(Some(admin)),
                |_, _| panic!("unchecked replacement of administrator options"),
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
                |_, _| panic!("different console user must not modify owner's host options"),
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
                |scope, next| {
                    saw_scope = Some(scope);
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
                |scope, next| {
                    saw_scope = Some(scope);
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
                |scope, next| {
                    saw_scope = Some(scope);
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
                |scope, next| {
                    saw_scope = Some(scope);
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
                |_, _| panic!("save must not be called when scope read fails"),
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
    fn uac_policy_sync_failure_preserves_previous_options() {
        let (dir, mgr) = temp_manager("uac-rollback");
        let console_a = SettingsScope::console("S-1-5-21-11-22-33-1001").unwrap();
        let system_probe = HostStore::for_dir(PathBuf::new(), true);
        let original = HostConfig {
            enabled: true,
            pre_login_access_enabled: false,
            pre_login_origin: None,
            pre_login_prev_uac: None,
            options: ServiceHostOptions {
                allow_uac_control: true,
                ..store::default_host_options()
            },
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
                |scope, next| {
                    saved_states.push((scope, next.clone()));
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
        assert!(saved_states.is_empty());
        assert_eq!(*mgr.config.lock().unwrap(), original);
        assert_eq!(mgr.store.load_config().unwrap(), original);

        // When policy sync succeeds, options and allow_uac_control update cleanly.
        let mut synced = None;
        let ok = console_a.with_request(|| {
            mgr.set_host_options_with_policy(
                toggled_off.clone(),
                || system_probe.write_scope(),
                || Ok(Some(console_a)),
                |_, next| mgr.store.save_config(next),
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

    /// Refuse every worker command during `run`.
    fn with_refusing_worker(manager: &HostManager, run: impl FnOnce() -> Response) -> Response {
        let wait = Duration::from_secs(3);
        let client = attach_test_worker(manager, wait);
        let stop = &manager.stop_flag;
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(Ordering::Acquire) {
                    let Ok(req) = recv_worker_message::<Envelope<WorkerCommand>>(
                        &client,
                        stop,
                        Some(Duration::from_millis(100)),
                    ) else {
                        continue;
                    };
                    let body = WorkerReply::Ack {
                        ok: false,
                        detail: String::new(),
                    };
                    let reply = Envelope { seq: req.seq, body };
                    let _ = send_worker_message(&client, stop, &reply, wait);
                }
            });
            let response = run();
            done.store(true, Ordering::Release);
            response
        })
    }

    #[test]
    fn a_policy_the_worker_did_not_confirm_is_not_reported_as_applied() {
        let (dir, manager) = temp_manager("policy-unconfirmed");
        let revision = || {
            let policy = manager.store.settings_enforcement().unwrap().policy;
            policy.revision
        };
        let grant = manager
            .authorize_settings_request(&Request::GetStatus)
            .unwrap();
        let reply = with_refusing_worker(&manager, || {
            manager
                .set_settings_protection(
                    revision(),
                    RemoteSettingsAccess::TrustedOnly,
                    LocalSettingsAuth::Off,
                    &grant,
                )
                .unwrap()
        });
        assert!(matches!(reply, Response::Error { .. }));
        let saved = manager.store.settings_enforcement().unwrap().policy;
        assert_eq!(saved.remote, RemoteSettingsAccess::TrustedOnly);

        let clear_rule = || {
            manager.set_peer_inbound_policy(
                "home.ts.net",
                "peer-a",
                "OFFICE",
                "100.64.1.10",
                PeerInboundPolicy::Default,
            )
        };
        let reply = with_refusing_worker(&manager, clear_rule);
        assert!(matches!(reply, Response::Error { .. }));
        assert!(matches!(clear_rule(), Response::Ack { ok: true, .. }));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The worker reads one command during `run` and never answers it.
    fn with_silent_worker(manager: &HostManager, run: impl FnOnce() -> Response) -> Response {
        let wait = Duration::from_secs(3);
        let client = attach_test_worker(manager, wait);
        let stop = &manager.stop_flag;
        std::thread::scope(|scope| {
            let read = scope.spawn(|| {
                recv_worker_message::<Envelope<WorkerCommand>>(&client, stop, Some(wait)).is_ok()
            });
            let response = run();
            assert!(read.join().unwrap(), "the worker was not asked");
            response
        })
    }

    #[test]
    fn a_policy_without_an_answer_of_the_worker_is_stored_but_said_to_be_unconfirmed() {
        use tailnet_desk_tailnet::VerifiedPeer;
        let (dir, manager) = temp_manager("policy-no-answer");
        let unconfirmed = |reply| {
            let Response::Error { message, .. } = reply else {
                panic!("{reply:?}");
            };
            assert!(message.contains("worker update unconfirmed"), "{message}");
            assert!(manager.worker.lock().unwrap().is_none(), "it still runs");
        };
        let grant = manager
            .authorize_settings_request(&Request::GetStatus)
            .unwrap();
        let policy = || manager.store.settings_enforcement().unwrap().policy;
        let revision = policy().revision;
        unconfirmed(with_silent_worker(&manager, || {
            let remote = RemoteSettingsAccess::TrustedOnly;
            manager
                .set_settings_protection(revision, remote, LocalSettingsAuth::Off, &grant)
                .unwrap()
        }));
        assert_eq!(policy().remote, RemoteSettingsAccess::TrustedOnly);

        // A device that signs in without asking, until its PC is blocked.
        manager.store.set_remember_policy(true).unwrap();
        let now = now_unix();
        let peer = VerifiedPeer {
            peer_id: "peer-a".into(),
            tailnet_name: "home.ts.net".into(),
            tags: Vec::new(),
            tags_verified: true,
            tailscale_ip: "100.64.1.10".parse().unwrap(),
            host_name: "OFFICE".into(),
            dns_name: String::new(),
            verified_at_unix: now,
            ttl_secs: 300,
        };
        let store = || manager.store.clone();
        let print = "f".repeat(64);
        crate::DeviceAttempt::prepare(store(), &peer, Some("host"), &print, false, now)
            .and_then(|attempt| attempt.offer(now))
            .and_then(|offer| offer.accept(&crate::DeviceSession::default(), [1; 32], now))
            .unwrap();
        let devices = || manager.store.device_access(now).unwrap().devices.len();
        assert_eq!(devices(), 1);
        let block = || {
            let blocked = PeerInboundPolicy::Blocked;
            manager.set_peer_inbound_policy("home.ts.net", "peer-a", "PC", "100.64.1.10", blocked)
        };
        let held = manager.store.invalidate_lock_for_test();
        unconfirmed(with_silent_worker(&manager, block));
        // Without a worker only the device is left, and that alone is a failure too.
        assert!(matches!(block(), Response::Error { .. }));
        drop(held);
        assert_eq!(
            store()
                .peer_inbound_policy("home.ts.net", "peer-a")
                .unwrap(),
            PeerInboundPolicy::Blocked
        );
        assert_eq!(devices(), 1);
        assert!(matches!(block(), Response::Ack { ok: true, .. }));
        assert_eq!(devices(), 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_settings_change_says_that_a_file_is_held_by_another_program() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
        let (dir, manager) = temp_manager("settings-held");
        let protect = |remote| {
            let policy = manager.store.settings_enforcement().unwrap().policy;
            let request = Request::SetSettingsProtection {
                expected_revision: policy.revision,
                remote,
                local: LocalSettingsAuth::Off,
            };
            crate::requests::dispatch_with_manager(&request, Some(&manager))
        };
        protect(RemoteSettingsAccess::TrustedOnly).unwrap();
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE).0)
            .open(dir.join("totp-otc.bin"))
            .unwrap();
        let error = protect(RemoteSettingsAccess::AllowAll).unwrap_err();
        // The app knows this text.
        assert_eq!(error.to_string(), "win32 error: a stored file is in use");
        drop(held);
        let saved = manager.store.settings_enforcement().unwrap().policy;
        assert_eq!(saved.remote, RemoteSettingsAccess::TrustedOnly);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_change_says_that_the_settings_file_is_in_use() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
        let (dir, manager) = temp_manager("config-held");
        manager.store.save_config(&HostConfig::default()).unwrap();
        let config = HostConfig::default().options;
        let changed = ServiceHostOptions {
            allow_host_curtain: !config.allow_host_curtain,
            ..config
        };
        let stored = || manager.store.load_config().unwrap().options;
        let mut open = std::fs::OpenOptions::new();
        let file = dir.join("host_config.json");
        let held = open.read(true).share_mode(0).open(&file).unwrap();
        // The app knows this text.
        let in_use = |answer: Response| {
            assert!(
                matches!(&answer, Response::Error { code: ErrorCode::Internal, message }
                    if message == "win32 error: a stored file is in use"),
                "{answer:?}"
            );
        };
        in_use(manager.set_host_options(changed.clone()));
        in_use(manager.set_host_enabled(true));
        in_use(manager.get_host_snapshot());
        // Not read since the start either. Changes are refused before that is asked.
        manager.config_unread.store(true, Ordering::Release);
        in_use(manager.get_host_snapshot());
        drop(held);
        manager.config_unread.store(false, Ordering::Release);
        // It can be read, but not replaced.
        let shared = (FILE_SHARE_READ | FILE_SHARE_WRITE).0;
        let held = open.share_mode(shared).open(&file).unwrap();
        in_use(manager.set_host_options(changed.clone()));
        in_use(manager.set_host_enabled(true));
        in_use(manager.set_allow_host_curtain(changed.allow_host_curtain));
        drop(held);
        assert!(stored() == config);
        assert!(matches!(
            manager.set_host_options(changed.clone()),
            Response::Ack { ok: true, .. }
        ));
        assert!(stored() == changed);

        // Damaged settings are not in use.
        std::fs::write(&file, b"damaged").unwrap();
        let answer = manager.set_host_options(changed);
        assert!(
            matches!(&answer, Response::Error { message, .. } if !message.contains("in use")),
            "{answer:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_grant_that_could_not_be_removed_is_not_reported_as_cleared() {
        let (dir, manager) = temp_manager("policy-revoke-failed");
        manager.store.set_remember_policy(true).unwrap();
        let rule = |policy| {
            manager.set_peer_inbound_policy("home.ts.net", "peer-a", "PC", "100.64.1.10", policy)
        };
        let stored = || {
            let store = &manager.store;
            store.peer_inbound_policy("home.ts.net", "peer-a").unwrap()
        };
        let ok = |reply| assert!(matches!(reply, Response::Ack { ok: true, .. }));
        let failed = |reply| assert!(matches!(reply, Response::Error { .. }));

        let held = manager.store.invalidate_lock_for_test();
        failed(rule(PeerInboundPolicy::Default));
        drop(held);
        ok(rule(PeerInboundPolicy::Default));

        // A blocked peer stays blocked until its old grant is gone, however often
        // the change is tried.
        ok(rule(PeerInboundPolicy::Blocked));
        let held = manager.store.invalidate_lock_for_test();
        for policy in [PeerInboundPolicy::Trusted, PeerInboundPolicy::Trusted] {
            failed(rule(policy));
            assert_eq!(stored(), PeerInboundPolicy::Blocked);
        }
        drop(held);
        ok(rule(PeerInboundPolicy::Trusted));
        assert_eq!(stored(), PeerInboundPolicy::Trusted);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn blocking_peer_enforces_worker_eviction_even_when_remember_store_is_corrupted() {
        let (dir, manager) = temp_manager("peer-policy-p01");
        // Corrupt remembered-host.bin so grant revocation fails.
        std::fs::write(dir.join("remembered-host.bin"), b"corrupted-grants").unwrap();
        let wait = Duration::from_secs(3);
        let client = attach_test_worker(&manager, wait);
        let stop = &manager.stop_flag;
        let mut received = None;
        std::thread::scope(|scope| {
            let rx_thread = scope.spawn(|| {
                let req: Envelope<WorkerCommand> =
                    recv_worker_message(&client, stop, Some(wait)).unwrap();
                let body = WorkerReply::Ack {
                    ok: true,
                    detail: "peer policy enforced".into(),
                };
                send_worker_message(&client, stop, &Envelope { seq: req.seq, body }, wait).unwrap();
                req.body
            });
            let res = manager.set_peer_inbound_policy(
                "home.ts.net",
                "peer-a",
                "OFFICE",
                "100.64.1.10",
                PeerInboundPolicy::Blocked,
            );
            assert!(matches!(res, Response::Error { .. }));
            received = Some(rx_thread.join().unwrap());
        });
        assert_eq!(
            received,
            Some(WorkerCommand::EnforcePeerPolicy {
                network: "home.ts.net".into(),
                peer_id: "peer-a".into(),
                policy: EffectiveInboundPolicy::Blocked,
            })
        );
        assert_eq!(
            manager
                .store
                .peer_inbound_policy("home.ts.net", "peer-a")
                .unwrap(),
            PeerInboundPolicy::Blocked
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// One session of the peer that the owner trusts, as the worker tells and changes it.
    struct LiveSession(Mutex<Option<ActiveSessionInfo>>);

    impl LiveSession {
        fn new() -> Self {
            Self(Mutex::new(Some(ActiveSessionInfo {
                session: tailnet_desk_protocol::ServiceHostSession {
                    session_id: "a".into(),
                    peer_id: "peer".into(),
                    peer_name: "PC".into(),
                    peer_ip: "100.64.0.9".into(),
                    state: "connected".into(),
                    view_only: false,
                    active_desktop: tailnet_desk_protocol::DesktopKind::Default,
                    uac_control_active: false,
                    privacy_paused: false,
                    pause: None,
                    host_curtain_active: false,
                    origin_auth_mode: Some(tailnet_desk_protocol::AuthMode::UnattendedPin),
                    otp_verified: false,
                },
                network: Some("net".into()),
                dns_suffix: Some("office.ts.net".into()),
            })))
        }

        fn paused(&self) -> Option<bool> {
            let live = self.0.lock().unwrap();
            live.as_ref().map(|a| a.session.privacy_paused)
        }

        fn answer(&self, command: &WorkerCommand) -> WorkerReply {
            let mut live = self.0.lock().unwrap();
            if let (WorkerCommand::SetPrivacyPaused { paused, .. }, Some(a)) =
                (command, live.as_mut())
            {
                a.session.privacy_paused = *paused;
            }
            match command {
                WorkerCommand::GetSnapshot => snapshot(live.as_ref()),
                _ => snapshot_or_ack(command, None),
            }
        }
    }

    /// The settings are locked for the user at this PC and for others.
    fn locked_manager(tag: &str) -> (PathBuf, HostManager) {
        let (dir, manager) = temp_manager(tag);
        let store = &manager.store;
        let pin = PinCredential::from_pin("739154").unwrap();
        store.save_pin(&pin).unwrap();
        store.import_secret(SETTINGS_KEY).unwrap();
        store
            .set_peer_inbound_policy(
                "net",
                "peer",
                "PC",
                "100.64.0.9",
                PeerInboundPolicy::Trusted,
            )
            .unwrap();
        protect(
            &manager,
            RemoteSettingsAccess::TrustedOnly,
            LocalSettingsAuth::PinOnly,
        );
        (dir, manager)
    }

    fn protect(manager: &HostManager, remote: RemoteSettingsAccess, local: LocalSettingsAuth) {
        let store = &manager.store;
        let revision = store.settings_enforcement().unwrap().policy.revision;
        Admin
            .with_request(|| store.save_settings_protection(revision, remote, local, true))
            .unwrap();
    }

    const SETTINGS_KEY: &str = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";

    fn set_paused(manager: &HostManager, paused: bool) -> Response {
        let request = Request::SetHostPrivacyPaused {
            paused,
            session_id: Some("a".into()),
            pause: None,
        };
        crate::requests::dispatch_with_manager(&request, Some(manager)).unwrap()
    }

    /// Runs `test` as a request of the user at this PC to the service.
    fn as_user(test: impl FnOnce()) {
        let user = Console([1; 32]);
        let _console = store::simulated::Service::start(Some(user));
        user.with_request(test);
    }

    fn ask_to_unlock(manager: &HostManager, pause: Option<u64>) -> Response {
        let request = Request::UnlockSettings {
            pin: Some("739154".into()),
            otp: None,
            pause,
        };
        crate::requests::dispatch_with_manager(&request, Some(manager)).unwrap()
    }

    fn unlock_with_pin(manager: &HostManager) -> bool {
        matches!(ask_to_unlock(manager, None), Response::SettingsAccessResponse { access }
            if access.lease_active)
    }

    #[test]
    fn resuming_needs_no_proof_and_leaves_the_settings_lock_as_it_is() {
        use LocalSettingsAuth::{Off, PinAndTotp, PinOnly, TotpOnly};
        use RemoteSettingsAccess::{AllowAll, PausedOrLocalOnly, TrustedOnly, TrustedWithOtp};
        let clip = |o: &mut ServiceHostOptions, on| o.share_clipboard_to_viewer = on;
        let rows = [Off, PinOnly, TotpOnly, PinAndTotp].map(|local| {
            [AllowAll, TrustedOnly, TrustedWithOtp, PausedOrLocalOnly].map(|remote| (local, remote))
        });
        as_user(|| {
            let (dir, manager) = locked_manager("resume-lock");
            let change = || {
                manager.config().options.share_clipboard_to_viewer = false;
                format!("{:?}", press(&manager, clip, true))
            };
            let live = LiveSession::new();
            let check = |local, remote| {
                let row = format!("{local:?} {remote:?}");
                protect(&manager, remote, local);
                let before = change();
                assert_eq!(
                    before.contains("Ack(true)"),
                    local == Off && matches!(remote, AllowAll | TrustedOnly),
                    "{row} {before}"
                );
                assert_ok(set_paused(&manager, true));
                let in_pause = change();
                assert_eq!(in_pause.contains("Ack(true)"), local == Off, "{row}");

                assert_ok(set_paused(&manager, false));
                assert_eq!(live.paused(), Some(false), "{row}");
                assert_eq!(change(), before, "{row}");

                // Neither is anything open that was unlocked in the pause.
                if local == PinOnly {
                    assert_ok(set_paused(&manager, true));
                    assert!(unlock_with_pin(&manager), "{row}");
                    assert!(change().contains("Ack(true)"), "{row}");
                    assert_ok(set_paused(&manager, false));
                    assert_eq!(change(), before, "{row}");
                }
            };
            let answer = |command: &WorkerCommand| live.answer(command);
            capture_commands_from(&manager, answer, || {
                for (local, remote) in rows.into_iter().flatten() {
                    check(local, remote);
                }
            });
            drop(manager);
            let _ = std::fs::remove_dir_all(dir);
        });
    }

    #[test]
    fn what_was_unlocked_in_a_pause_ends_when_the_session_is_resumed() {
        let user = Console([1; 32]);
        let clip = |o: &mut ServiceHostOptions, on| o.share_clipboard_to_viewer = on;
        let asks_for_pin = |manager: &HostManager| {
            manager.config().options.share_clipboard_to_viewer = false;
            let answer = user.with_request(|| press(manager, clip, true));
            matches!(answer, Response::Error { message, .. }
                if message == "settings auth required: pin")
        };
        let recent_proof = |manager: &HostManager| {
            let factors = LocalSettingsAuth::PinOnly.required_factors();
            (manager.settings_access).has_recent_console_proof(&manager.store, factors)
        };
        // Nobody asks about the settings before the viewer has left.
        let _console = store::simulated::Service::start(Some(user));
        let (dir, manager) = user.with_request(|| locked_manager("resume-lease"));
        let live = LiveSession::new();
        capture_commands_from(
            &manager,
            |command| live.answer(command),
            || {
                user.with_request(|| {
                    assert_ok(set_paused(&manager, true));
                    assert!(unlock_with_pin(&manager) && recent_proof(&manager));
                    assert_ok(set_paused(&manager, false));
                    *live.0.lock().unwrap() = None;
                    assert!(!recent_proof(&manager));
                    assert!(asks_for_pin(&manager));
                });
            },
        );

        // The same for what the viewer unlocked before the pause.
        let live = LiveSession::new();
        capture_commands_from(
            &manager,
            |command| live.answer(command),
            || {
                user.with_request(|| {
                    assert!(unlock_with_pin(&manager) && !asks_for_pin(&manager));
                    assert_ok(set_paused(&manager, true));
                    assert_ok(set_paused(&manager, false));
                    assert!(asks_for_pin(&manager));
                });
            },
        );

        // The unlock began in the pause and ends after the request to resume has come.
        let live = LiveSession::new();
        live.0
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .session
            .privacy_paused = true;
        let (asked, unlocking) = std::sync::mpsc::channel();
        let looks = AtomicU64::new(0);
        let answer = |command: &WorkerCommand| {
            // The first look is the one of the gate. An unlock takes its turn after that.
            if *command == WorkerCommand::GetSnapshot && looks.fetch_add(1, Ordering::Relaxed) == 1
            {
                asked.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(300));
            }
            live.answer(command)
        };
        capture_commands_from(&manager, answer, || {
            std::thread::scope(|scope| {
                let unlock = scope.spawn(|| as_user(|| assert!(unlock_with_pin(&manager))));
                unlocking.recv().unwrap();
                assert_ok(user.with_request(|| set_paused(&manager, false)));
                assert_eq!(live.paused(), Some(false));
                unlock.join().unwrap();
            });
            *live.0.lock().unwrap() = None;
            assert!(asks_for_pin(&manager));
        });
        drop(manager);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_unlock_is_void_if_the_session_or_its_pause_changed_after_the_gate() {
        type Change = fn(&mut Option<ActiveSessionInfo>);
        let rows: [(&str, bool, Change); 6] = [
            ("nothing", true, |_| ()),
            ("resumed", false, |live| {
                live.as_mut().unwrap().session.privacy_paused = false;
            }),
            ("resumed and paused again", false, |live| {
                live.as_mut().unwrap().session.pause = Some(6);
            }),
            ("another session", false, |live| {
                live.as_mut().unwrap().session.session_id = "b".into();
            }),
            ("the viewer left", false, |live| *live = None),
            ("the viewer is coming back", false, |live| {
                live.as_mut().unwrap().session.state = "reconnecting".into();
            }),
        ];
        as_user(|| {
            let (dir, manager) = locked_manager("unlock-void");
            // The viewer may unlock the settings too, so the gate lets it through either way.
            protect(
                &manager,
                RemoteSettingsAccess::AllowAll,
                LocalSettingsAuth::PinOnly,
            );
            for (row, unlocks, change) in rows {
                manager.settings_access.invalidate_all_leases();
                let live = LiveSession::new();
                if let Some(active) = live.0.lock().unwrap().as_mut() {
                    active.session.privacy_paused = true;
                    active.session.pause = Some(5);
                }
                let looks = AtomicU64::new(0);
                let answer = |command: &WorkerCommand| {
                    if *command == WorkerCommand::GetSnapshot
                        && looks.fetch_add(1, Ordering::Relaxed) == 1
                    {
                        change(&mut live.0.lock().unwrap());
                    }
                    live.answer(command)
                };
                capture_commands_from(&manager, answer, || {
                    let answer = ask_to_unlock(&manager, None);
                    let open = manager.settings_snapshot(Console([1; 32])).lease_active;
                    assert_eq!(open, unlocks, "{row}");
                    if !unlocks {
                        assert!(
                            matches!(&answer, Response::Error { message, .. }
                                if message == STATE_CHANGED_MSG),
                            "{row} {answer:?}"
                        );
                    }
                });
            }
            drop(manager);
            let _ = std::fs::remove_dir_all(dir);
        });
    }

    #[test]
    fn an_unlock_counts_only_for_the_pause_that_the_page_showed() {
        as_user(|| {
            let (dir, manager) = locked_manager("unlock-shown");
            // The viewer may change nothing, so the gate would refuse it as "blocked".
            protect(
                &manager,
                RemoteSettingsAccess::PausedOrLocalOnly,
                LocalSettingsAuth::PinOnly,
            );
            let blocked = || {
                let log = manager.store.read_security_log(now_unix()).unwrap();
                let event = "settingsBlockedRemote";
                log.iter().filter(|e| e.event == event).count()
            };
            // The number that the page sends, that of the session, and whether it is paused.
            for (shown, now, unlocks) in [
                (Some(5), Some((Some(5), true)), true),
                (Some(4), Some((Some(5), true)), false),
                (Some(5), Some((Some(5), false)), false),
                (Some(5), None, false),
                (Some(5), Some((None, true)), false),
                (None, Some((Some(5), true)), true),
                (None, Some((Some(5), false)), false),
                (None, None, true),
            ] {
                let row = format!("{shown:?} {now:?}");
                let before = blocked();
                manager.settings_access.invalidate_all_leases();
                let live = LiveSession::new();
                {
                    let mut live = live.0.lock().unwrap();
                    match now {
                        Some((pause, paused)) => {
                            let session = &mut live.as_mut().unwrap().session;
                            (session.pause, session.privacy_paused) = (pause, paused);
                        }
                        None => *live = None,
                    }
                }
                capture_commands_from(
                    &manager,
                    |command| live.answer(command),
                    || {
                        let answer = ask_to_unlock(&manager, shown);
                        let changed = matches!(&answer, Response::Error { message, .. }
                            if message == STATE_CHANGED_MSG);
                        assert_eq!(changed, !unlocks && shown.is_some(), "{row} {answer:?}");
                        let open = manager.settings_snapshot(Console([1; 32])).lease_active;
                        assert_eq!(open, unlocks, "{row}");
                    },
                );
                // A page that was late is no attempt of the viewer.
                let refused_for_viewer = !unlocks && shown.is_none();
                assert_eq!(blocked() > before, refused_for_viewer, "{row}");
            }
            drop(manager);
            let _ = std::fs::remove_dir_all(dir);
        });
    }

    #[test]
    fn an_unlock_while_the_viewer_is_away_in_a_pause_ends_with_the_pause() {
        let clip = |o: &mut ServiceHostOptions, on| o.share_clipboard_to_viewer = on;
        as_user(|| {
            let (dir, manager) = locked_manager("unlock-away");
            let change = || {
                manager.config().options.share_clipboard_to_viewer = false;
                format!("{:?}", press(&manager, clip, true))
            };
            let live = LiveSession::new();
            let set = |state: &str, pause| {
                let mut live = live.0.lock().unwrap();
                let session = &mut live.as_mut().unwrap().session;
                session.state = state.into();
                (session.pause, session.privacy_paused) = (Some(pause), true);
            };
            capture_commands_from(
                &manager,
                |command| live.answer(command),
                || {
                    set("reconnecting", 5);
                    let unlocks = ask_to_unlock(&manager, Some(5));
                    assert!(
                        matches!(unlocks, Response::SettingsAccessResponse { .. }),
                        "{unlocks:?}"
                    );
                    assert!(change().contains("Ack(true)"));
                    // The viewer comes back to the pause, and then it is over.
                    set("connected", 6);
                    assert_ok(set_paused(&manager, false));
                    let refused = change();
                    assert!(refused.contains("Unauthorized"), "{refused}");
                    // The same if the pause ended while the viewer was away.
                    set("reconnecting", 7);
                    assert!(unlock_with_pin(&manager));
                    assert_ok(set_paused(&manager, false));
                    assert!(
                        matches!(ask_to_unlock(&manager, Some(7)), Response::Error { message, .. }
                            if message == STATE_CHANGED_MSG)
                    );
                    live.0.lock().unwrap().as_mut().unwrap().session.state = "connected".into();
                    let refused = change();
                    assert!(refused.contains("Unauthorized"), "{refused}");
                },
            );
            drop(manager);
            let _ = std::fs::remove_dir_all(dir);
        });
    }

    #[test]
    fn a_resume_whose_caller_gave_up_is_not_carried_out() {
        let user = Console([1; 32]);
        let _console = store::simulated::Service::start(Some(user));
        let (dir, manager) = user.with_request(|| locked_manager("resume-gave-up"));
        let unlocked = || {
            let access = user.with_request(|| manager.settings_snapshot(user));
            access.lease_active
        };
        let live = LiveSession::new();
        capture_commands_from(
            &manager,
            |command| live.answer(command),
            || {
                assert_ok(set_paused(&manager, true));
                assert!(user.with_request(|| unlock_with_pin(&manager)));
                let late = crate::caller::while_asked(|| false, || set_paused(&manager, false));
                assert!(matches!(late, Response::Error { .. }));
                assert_eq!(live.paused(), Some(true));
                assert!(unlocked(), "nothing was resumed");
                let in_time = crate::caller::while_asked(|| true, || set_paused(&manager, false));
                assert_ok(in_time);
                assert_eq!(live.paused(), Some(false));
            },
        );
        drop(manager);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Answer every worker command during `run` with an Ack and return the commands.
    fn capture_commands(manager: &HostManager, run: impl FnOnce()) -> Vec<WorkerCommand> {
        capture_commands_with_session(manager, None, run)
    }

    fn capture_commands_with_session(
        manager: &HostManager,
        active: Option<&ActiveSessionInfo>,
        run: impl FnOnce(),
    ) -> Vec<WorkerCommand> {
        capture_commands_from(manager, |command| snapshot_or_ack(command, active), run)
    }

    #[test]
    fn service_receive_notice_is_only_for_the_saving_user_in_the_same_console() {
        use crate::{caller::Caller, worker_ipc::WorkerReceive};
        let item = WorkerReceive {
            user_sid: "recipient".into(),
            windows_session: 3,
            id: "local-completion".into(),
            saved_name: "finished.txt".into(),
            size_bytes: 17,
            expires_at_tick: Some(1234),
        };
        let for_client = |sid: &str, session, admin| {
            let client = Caller {
                sid: sid.into(),
                session,
                admin,
            };
            receive_notices(vec![item.clone()], Some(&client))
        };
        assert!(receive_notices(vec![item.clone()], None).is_empty());
        assert!(for_client("someone-else", 3, true).is_empty());
        assert!(for_client("recipient", 4, false).is_empty());
        assert!(for_client("S-1-5-18", 0, true).is_empty());
        for admin in [false, true] {
            let shown = for_client("recipient", 3, admin);
            assert_eq!(
                serde_json::to_value(shown).unwrap(),
                serde_json::json!([{
                    "id": "local-completion", "savedName": "finished.txt",
                    "sizeBytes": 17, "expiresAtTick": 1234
                }])
            );
        }
    }

    fn snapshot(active: Option<&ActiveSessionInfo>) -> WorkerReply {
        WorkerReply::Snapshot(Box::new(WorkerSnapshot {
            bind_ip: None,
            port: DEFAULT_PORT,
            unattended_pin_configured: true,
            host_fingerprint_sha256: None,
            allow_uac_control: false,
            allow_hevc: false,
            active_session: active.map(|a| a.session.clone()),
            active_network: active.and_then(|a| a.network.clone()),
            active_dns_suffix: active.and_then(|a| a.dns_suffix.clone()),
            pending_approvals: Vec::new(),
            recent_receives: Vec::new(),
            not_receiving: None,
        }))
    }

    fn snapshot_or_ack(command: &WorkerCommand, active: Option<&ActiveSessionInfo>) -> WorkerReply {
        match (command, active) {
            (WorkerCommand::GetSnapshot, Some(_)) => snapshot(active),
            _ => WorkerReply::Ack {
                ok: true,
                detail: "enforced".into(),
            },
        }
    }

    fn capture_commands_from(
        manager: &HostManager,
        answer: impl Fn(&WorkerCommand) -> WorkerReply + Sync,
        run: impl FnOnce(),
    ) -> Vec<WorkerCommand> {
        // Also stop the reader if an assertion in the callback unwinds.
        struct Finish<'a>(&'a AtomicBool);
        impl Drop for Finish<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let wait = Duration::from_secs(3);
        let client = attach_test_worker(manager, wait);
        let stop = &manager.stop_flag;
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let mut seen = Vec::new();
                while !done.load(Ordering::Acquire) {
                    let Ok(req) = recv_worker_message::<Envelope<WorkerCommand>>(
                        &client,
                        stop,
                        Some(Duration::from_millis(100)),
                    ) else {
                        continue;
                    };
                    let body = answer(&req.body);
                    let reply = Envelope { seq: req.seq, body };
                    send_worker_message(&client, stop, &reply, wait).unwrap();
                    seen.push(req.body);
                }
                seen
            });
            let finish = Finish(&done);
            run();
            drop(finish);
            worker.join().unwrap()
        })
    }

    #[test]
    fn v13_option_edits_push_complete_options_and_target_only_the_capped_peer() {
        let (dir, manager) = temp_manager("v13-live-options");
        assert!(matches!(
            manager.set_host_enabled(true),
            Response::Ack { ok: true, .. }
        ));
        let deadline = now_unix() + 3600;
        let seen = capture_commands(&manager, || {
            assert!(matches!(
                manager.set_auto_lock_on_disconnect(true),
                Response::HostSnapshot {
                    auto_lock_on_disconnect: true,
                    ..
                }
            ));
            assert!(matches!(
                manager.set_allow_ghost_pointer(false),
                Response::HostSnapshot {
                    allow_ghost_pointer: false,
                    ..
                }
            ));
            assert!(matches!(
                manager.set_host_disarm_at(Some(deadline)),
                Response::HostSnapshot { host_disarm_at_unix: Some(at), .. } if at == deadline
            ));
            for capped in [true, false] {
                assert!(matches!(
                    manager.set_peer_view_only(
                        "home.ts.net",
                        "peer-1",
                        "PC",
                        "100.64.0.42",
                        capped
                    ),
                    Response::HostSnapshot { .. }
                ));
            }
        });
        let edits = seen
            .iter()
            .filter(|cmd| !matches!(cmd, WorkerCommand::GetSnapshot))
            .collect::<Vec<_>>();
        assert_eq!(edits.len(), 4);
        let mut options = store::default_host_options();
        options.auto_lock_on_disconnect = true;
        assert_eq!(edits[0], &WorkerCommand::update_options(options.clone()));
        options.allow_ghost_pointer = false;
        assert_eq!(edits[1], &WorkerCommand::update_options(options.clone()));
        options.host_disarm_at_unix = Some(deadline);
        assert_eq!(edits[2], &WorkerCommand::update_options(options));
        assert_eq!(
            edits[3],
            &WorkerCommand::EnforcePeerViewOnly {
                network: "home.ts.net".into(),
                peer_id: "peer-1".into(),
            }
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn tag_network() -> (String, String) {
        ("tailnet-1".into(), "office.ts.net".into())
    }

    fn tag_policy(tags: &[&str]) -> PeerTagPolicy {
        let (network, dns_suffix) = tag_network();
        PeerTagPolicy {
            network,
            dns_suffix,
            tags: tags.iter().map(|tag| (*tag).into()).collect(),
            ..Default::default()
        }
    }

    fn save_tags(
        manager: &HostManager,
        policy: &PeerTagPolicy,
        probe: impl FnOnce() -> Option<(String, String)>,
    ) -> Response {
        let request = Request::SetPeerTagPolicy {
            policy: policy.clone(),
        };
        manager.set_peer_tag_policy_with(
            policy,
            || manager.authorize_settings_request(&request),
            probe,
        )
    }

    #[test]
    fn peer_tag_policy_uses_the_settings_unlock_instead_of_windows_approval() {
        as_user(|| {
            let (dir, manager) = locked_manager("tag-admin-proof");
            let active = tag_policy(&["tag:ops"]);
            Admin
                .with_request(|| manager.store.change_peer_tag_policy(&active))
                .unwrap();
            let dormant = PeerTagPolicy {
                inactive_tags: active.tags.clone(),
                ..active.clone()
            };
            let request = Request::SetPeerTagPolicy {
                policy: dormant.clone(),
            };
            let change = || manager.answer(&request);
            assert_unauthorized_reason(change(), "settings auth required: pin");
            assert!(unlock_with_pin(&manager));
            done(change());
            let (owner, stored) = manager.store.scoped_peer_tag_policy().unwrap();
            assert!(owner == Some(Admin));
            assert_eq!(stored, dormant);
            assert!(owner_of(&manager).is_none());
            manager.lock_settings();
            let clear = Request::SetPeerTagPolicy {
                policy: PeerTagPolicy::default(),
            };
            assert_unauthorized_reason(manager.answer(&clear), "settings auth required: pin");
            assert_eq!(manager.store.peer_tag_policy().unwrap(), dormant);
            assert!(unlock_with_pin(&manager));
            done(manager.answer(&clear));
            assert_eq!(
                manager.store.peer_tag_policy().unwrap(),
                PeerTagPolicy::default()
            );
            let _ = std::fs::remove_dir_all(dir);
        });
    }

    #[test]
    fn peer_tag_policy_one_otp_unlock_covers_seven_console_changes_on_an_admin_host() {
        as_user(|| {
            let (dir, manager) = temp_manager("tag-otp");
            let store = &manager.store;
            let mut policy = tag_policy(&[
                "tag:a", "tag:b", "tag:c", "tag:d", "tag:e", "tag:f", "tag:g",
            ]);
            let host = HostConfig {
                enabled: true,
                pre_login_access_enabled: true,
                pre_login_origin: Some(PreLoginOrigin::Console([1; 32])),
                ..HostConfig::default()
            };
            Admin.with_request(|| {
                store.save_config(&host).unwrap();
                store.import_secret(SETTINGS_KEY).unwrap();
                store.change_peer_tag_policy(&policy).unwrap();
            });
            protect(
                &manager,
                RemoteSettingsAccess::TrustedOnly,
                LocalSettingsAuth::TotpOnly,
            );
            let clear = Request::SetPeerTagPolicy {
                policy: PeerTagPolicy::default(),
            };
            assert_unauthorized_reason(manager.answer(&clear), "settings auth required: otp");
            let code = store::totp_otc::test_totp_code(SETTINGS_KEY, now_unix());
            let unlock = manager.answer(&Request::UnlockSettings {
                pin: None,
                otp: Some(std::str::from_utf8(&*code).unwrap().into()),
                pause: None,
            });
            assert!(
                matches!(unlock, Response::SettingsAccessResponse { access } if access.lease_active)
            );
            for tag in &policy.tags {
                policy.inactive_tags.push(tag.clone());
                done(save_tags(&manager, &policy, || Some(tag_network())));
                assert_eq!(store.peer_tag_policy().unwrap(), policy);
            }
            policy.inactive_tags.clear();
            done(save_tags(&manager, &policy, || Some(tag_network())));
            assert_eq!(store.peer_tag_policy().unwrap(), policy);
            assert!(owner_of(&manager) == Some(Admin));
            assert_eq!(store.load_config().unwrap(), host);
            manager.lock_settings();
            assert_unauthorized_reason(manager.answer(&clear), "settings auth required: otp");
            let _ = std::fs::remove_dir_all(dir);
        });
    }

    #[test]
    fn peer_tag_policy_first_and_readded_tags_on_an_admin_host_stay_shared() {
        let console = store::simulated::Service::start(Some(ALICE));
        let _registry = store::simulated::UacControl::start(Some(1));
        let (dir, initial) = temp_manager("admin-tag-owner");
        let host = HostConfig {
            enabled: true,
            ..HostConfig::default()
        };
        initial.store.save_config_in_scope(Admin, &host).unwrap();
        let manager = HostManager::new(initial.store.clone());
        let save = |caller: SettingsScope, policy: &PeerTagPolicy| {
            console.switch(Some(caller));
            done(caller.with_request(|| save_tags(&manager, policy, || Some(tag_network()))));
            let (owner, saved) = manager.store.scoped_peer_tag_policy().unwrap();
            assert!(owner == policy.has_entries().then_some(Admin));
            assert_eq!(&saved, policy);
        };
        let first = tag_policy(&["tag:ops"]);
        let both = tag_policy(&["tag:ops", "tag:help"]);
        save(ALICE, &first);
        save(BOB, &both);
        save(BOB, &PeerTagPolicy::default());
        save(BOB, &first);
        save(ALICE, &both);
        assert!(owner_of(&manager) == Some(Admin));
        assert_eq!(manager.store.load_config().unwrap(), host);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn checked_host_options_respect_the_console_origin_of_an_admin_host() {
        let console = store::simulated::Service::start(Some(BOB));
        let registry = store::simulated::UacControl::start(Some(1));
        // Recovery may have turned hosting off but not yet returned it to Alice.
        let alice = Some(PreLoginOrigin::Console([1; 32]));
        for (enabled, origin) in [(true, alice), (false, alice), (true, None)] {
            let (dir, initial) = temp_manager("shared-host-options");
            let pre_login_access_enabled = enabled && origin.is_some();
            let mut expected = HostConfig {
                enabled,
                pre_login_access_enabled,
                pre_login_origin: origin,
                pre_login_prev_uac: pre_login_access_enabled.then_some(false),
                options: ServiceHostOptions {
                    allow_uac_control: true,
                    ..store::default_host_options()
                },
            };
            initial
                .store
                .save_config_in_scope(Admin, &expected)
                .unwrap();
            initial.store.save_pin_in_scope(Admin, &some_pin()).unwrap();
            let manager = HostManager::new(initial.store.clone());
            type Toggle = fn(&mut ServiceHostOptions);
            let mut edit = |caller: SettingsScope, toggle: Toggle, denial: Option<&str>| {
                // Take a fresh snapshot as this caller, after the console switch.
                let (was, switch) = caller.with_request(|| on_show(&manager));
                assert_eq!(was, expected.options);
                let mut options = was.clone();
                toggle(&mut options);
                let reply = caller.with_request(|| {
                    manager.answer(&Request::SetHostOptions {
                        options,
                        was: Some(was),
                        state: switch.shown,
                    })
                });
                if let Some(reason) = denial {
                    assert_unauthorized_reason(reply, reason);
                } else {
                    done(reply);
                    toggle(&mut expected.options);
                }
                let (owner, saved) = manager.store.scoped_config().unwrap().unwrap();
                assert!(owner == Admin);
                assert_eq!(saved, expected);
                assert_eq!(*manager.config(), expected);
                assert_eq!(registry.value(), Some(1));
            };
            let clipboard = |o: &mut ServiceHostOptions| {
                o.share_clipboard_to_viewer = !o.share_clipboard_to_viewer;
            };
            let display = |o: &mut ServiceHostOptions| {
                o.allow_remote_vdd_control = !o.allow_remote_vdd_control;
            };
            console.switch(Some(BOB));
            let foreign = origin.map(|_| "host configuration belongs to another account");
            edit(BOB, clipboard, foreign);
            edit(BOB, display, foreign);
            edit(
                BOB,
                |o| o.auto_create_vdd_on_headless = !o.auto_create_vdd_on_headless,
                foreign,
            );
            edit(
                BOB,
                |o| o.cleanup_temp_vdd_on_disconnect = !o.cleanup_temp_vdd_on_disconnect,
                foreign,
            );
            edit(Admin, display, None);
            console.switch(Some(ALICE));
            edit(ALICE, clipboard, None);
            edit(ALICE, display, None);
            edit(
                ALICE,
                |o| o.allow_uac_control = !o.allow_uac_control,
                Some("administrator required for host configuration"),
            );
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn peer_tag_policy_on_a_pre_login_host_preserves_the_original_account() {
        for enabled in [true, false] {
            let console = store::simulated::Service::start(Some(BOB));
            let (dir, manager) = temp_manager("tag-pre-login");
            let host = HostConfig {
                enabled,
                pre_login_access_enabled: enabled,
                pre_login_origin: Some(PreLoginOrigin::Console([1; 32])),
                ..HostConfig::default()
            };
            manager.store.save_config_in_scope(Admin, &host).unwrap();
            let policy = tag_policy(&["tag:ops"]);
            assert_unauthorized(
                BOB.with_request(|| save_tags(&manager, &policy, || panic!("foreign"))),
            );
            console.switch(Some(ALICE));
            done(ALICE.with_request(|| save_tags(&manager, &policy, || Some(tag_network()))));
            assert!(manager.store.scoped_peer_tag_policy().unwrap().0 == Some(ALICE));
            assert!(owner_of(&manager) == Some(Admin));
            assert_unauthorized_reason(
                ALICE.with_request(|| manager.set_host_enabled(true)),
                "administrator required for host configuration",
            );
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn peer_tag_policy_foreign_owner_and_remote_self_escalation_stay_blocked() {
        let console = store::simulated::Service::start(Some(BOB));
        let (dir, manager) = temp_manager("tag-admin-owner");
        let active = tag_policy(&["tag:ops"]);
        BOB.with_request(|| manager.store.change_peer_tag_policy(&active))
            .unwrap();
        manager
            .store
            .save_config_in_scope(Admin, &HostConfig::default())
            .unwrap();
        let request = Request::SetPeerTagPolicy {
            policy: PeerTagPolicy {
                inactive_tags: active.tags.clone(),
                ..active.clone()
            },
        };
        console.switch(Some(ALICE));
        assert_unauthorized_reason(
            ALICE.with_request(|| manager.answer(&request)),
            "host configuration belongs to another account",
        );
        console.switch(Some(BOB));
        let viewer = test_remote_session();
        BOB.with_request(|| {
            manager.store.set_peer_inbound_policy(
                &active.network,
                &viewer.session.peer_id,
                &viewer.session.peer_name,
                &viewer.session.peer_ip,
                PeerInboundPolicy::Trusted,
            )
        })
        .unwrap();
        capture_commands_from(
            &manager,
            |cmd| snapshot_or_ack(cmd, Some(&viewer)),
            || {
                for actor in [BOB, Admin] {
                    assert_unauthorized_reason(
                        actor.with_request(|| manager.answer(&request)),
                        "settings locked: remote session cannot escalate own trust",
                    );
                }
            },
        );
        assert_eq!(manager.store.peer_tag_policy().unwrap(), active);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn peer_tag_policy_checks_binding_and_owner_again_after_the_probe() {
        let console = store::simulated::Service::start(Some(ALICE));
        let (dir, manager) = temp_manager("tag-owner");
        let store = &manager.store;
        ALICE
            .with_request(|| store.save_config(&HostConfig::default()))
            .unwrap();
        let policy = tag_policy(&["tag:ops"]);
        let no_probe = || -> Option<(String, String)> { panic!("must refuse before probing") };
        assert_unauthorized(save_tags(&manager, &policy, no_probe));
        console.switch(Some(BOB));
        assert_unauthorized(BOB.with_request(|| save_tags(&manager, &policy, no_probe)));
        console.switch(Some(ALICE));
        ALICE.with_request(|| {
            let invalid = tag_policy(&["tag:Ops"]);
            assert_unauthorized(save_tags(&manager, &invalid, no_probe));
            let mut unbound = tag_policy(&["tag:ops"]);
            unbound.dns_suffix.clear();
            assert_unauthorized(save_tags(&manager, &unbound, no_probe));
            for network in [
                None,
                Some(("other".into(), policy.dns_suffix.clone())),
                Some((policy.network.clone(), "other.ts.net".into())),
            ] {
                assert_state_changed(save_tags(&manager, &policy, || network));
            }
            assert_state_changed(save_tags(&manager, &policy, || {
                console.switch(Some(BOB));
                Some(tag_network())
            }));
        });
        assert_eq!(store.peer_tag_policy().unwrap(), PeerTagPolicy::default());
        done(Admin.with_request(|| save_tags(&manager, &policy, || Some(tag_network()))));
        assert!(owner_of(&manager) == Some(ALICE));
        assert!(!manager.is_enabled());
        let disable = Request::SetPeerTagPolicy {
            policy: PeerTagPolicy::default(),
        };
        assert_unauthorized(BOB.with_request(|| manager.answer(&disable)));
        assert_eq!(store.peer_tag_policy().unwrap(), policy);
        done(Admin.with_request(|| manager.answer(&disable)));
        assert_eq!(store.peer_tag_policy().unwrap(), PeerTagPolicy::default());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn peer_tag_policy_admin_registry_allows_one_checked_switch_before_host_creation() {
        let _console = store::simulated::Service::start(Some(ALICE));
        let _registry = store::simulated::UacControl::start(Some(1));
        let (dir, manager) = ALICE.with_request(|| locked_manager("admin-tags-switch"));
        let snapshot = || match ALICE.with_request(|| manager.get_host_snapshot()) {
            Response::HostSnapshot {
                enabled: false,
                pre_login_access_enabled: false,
                checked_host_options: true,
                settings_scope,
                state: Some(state),
                options: Some(options),
                ..
            } => (settings_scope, state, *options),
            reply => panic!("unexpected state: {reply:?}"),
        };
        let save = |policy: &PeerTagPolicy| {
            Admin
                .with_request(|| manager.store.change_peer_tag_policy(policy))
                .unwrap()
        };
        assert_eq!(snapshot().0, HostSettingsScope::User);
        let dormant = PeerTagPolicy {
            inactive_tags: vec!["tag:ops".into()],
            ..tag_policy(&["tag:ops"])
        };
        save(&dormant);
        let (scope, shown, was) = snapshot();
        assert_eq!(scope, HostSettingsScope::Admin);
        assert_eq!(snapshot().0, scope); // Also when the device list is cached.
        let on = !was.share_clipboard_to_viewer;
        let request = Request::SetHostOptions {
            options: ServiceHostOptions {
                share_clipboard_to_viewer: on,
                ..was.clone()
            },
            was: Some(was),
            state: Some(shown),
        };
        let apply = |caller: SettingsScope| caller.with_request(|| manager.answer(&request));
        assert_unauthorized_reason(apply(ALICE), "settings auth required: pin");
        assert!(ALICE.with_request(|| unlock_with_pin(&manager)));
        ALICE.with_request(|| manager.lock_settings());
        assert_unauthorized_reason(apply(Admin), "settings auth required: pin");
        assert!(ALICE.with_request(|| unlock_with_pin(&manager)));

        // A click must still refer to the same kind of host when it arrives.
        save(&PeerTagPolicy::default());
        assert_eq!(snapshot().0, HostSettingsScope::User);
        assert_state_changed(apply(ALICE));
        assert!(owner_of(&manager).is_none());
        save(&dormant);
        assert_eq!(snapshot().0, HostSettingsScope::Admin);
        done(apply(ALICE));
        let (owner, cfg) = manager.store.scoped_config().unwrap().unwrap();
        assert!(owner == Admin && !cfg.enabled && !cfg.pre_login_access_enabled);
        assert_eq!(cfg.options.share_clipboard_to_viewer, on);
        assert_eq!(manager.store.peer_tag_policy().unwrap(), dormant);
        assert_state_changed(apply(Admin));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn peer_tag_policy_admin_claim_covers_all_shared_switches_after_an_unbound_upgrade() {
        use crate::prelogin::{change_host_option, parse_host_option_args, PRELOGIN_EXIT_OK};

        let _console = store::simulated::Service::start(Some(ALICE));
        let check = |name: &str, field: fn(&mut ServiceHostOptions) -> &mut bool| {
            let _registry = store::simulated::UacControl::start(None);
            let (dir, initial) = temp_manager("legacy-tag-claim");
            let legacy = HostConfig {
                enabled: true,
                pre_login_access_enabled: true,
                options: ServiceHostOptions {
                    allow_remote_vdd_control: true,
                    allow_host_curtain: true,
                    allow_hevc: true,
                    ..store::default_host_options()
                },
                ..HostConfig::default()
            };
            initial
                .store
                .save_config_in_scope(SettingsScope::Unbound, &legacy)
                .unwrap();
            let manager = HostManager::new(initial.store.clone());
            let policy = tag_policy(&["tag:ops"]);
            done(Admin.with_request(|| save_tags(&manager, &policy, || Some(tag_network()))));
            // Read the persisted legacy record, not an injected scope.
            let manager = HostManager::new(manager.store.clone());
            let Response::HostSnapshot {
                settings_scope: HostSettingsScope::Admin,
                enabled: false,
                pre_login_access_enabled: false,
                checked_host_options: true,
                state: Some(shown),
                options: Some(options),
                recovery,
                ..
            } = ALICE.with_request(|| manager.get_host_snapshot())
            else {
                panic!("the first switch needs a checked snapshot for {name}");
            };
            assert!(recovery.enable_host);
            let mut expected = HostConfig::default();
            assert_eq!(*options, expected.options);
            let on = field(&mut expected.options);
            *on = !*on;
            if name == "allowUacControl" {
                let change = parse_host_option_args(&[
                    "--set-host-option".into(),
                    name.into(),
                    (if *on { "on" } else { "off" }).into(),
                    shown.to_string().into(),
                ])
                .unwrap();
                let result = Admin.with_request(|| {
                    change_host_option(
                        &change,
                        |req| Ok(manager.answer(req)),
                        |req| {
                            assert_unauthorized_reason(
                                ALICE.with_request(|| manager.answer(req)),
                                "administrator required for host configuration",
                            );
                            assert!(owner_of(&manager).is_none());
                            Ok(Some(manager.answer(req)))
                        },
                    )
                });
                assert_eq!(result, PRELOGIN_EXIT_OK, "{name}");
            } else {
                done(ALICE.with_request(|| {
                    manager.answer(&Request::SetHostOptions {
                        options: expected.options.clone(),
                        was: Some(*options),
                        state: Some(shown),
                    })
                }));
            }
            let (owner, saved) = manager.store.scoped_config().unwrap().unwrap();
            assert!(owner == Admin);
            assert_eq!(saved, expected, "{name}");
            assert_eq!(manager.store.peer_tag_policy().unwrap(), policy);
            let _ = std::fs::remove_dir_all(dir);
        };
        check("shareClipboardToViewer", |o| {
            &mut o.share_clipboard_to_viewer
        });
        check("autoCreateVddOnHeadless", |o| {
            &mut o.auto_create_vdd_on_headless
        });
        check("allowRemoteVddControl", |o| &mut o.allow_remote_vdd_control);
        check("cleanupTempVddOnDisconnect", |o| {
            &mut o.cleanup_temp_vdd_on_disconnect
        });
        check("allowUacControl", |o| &mut o.allow_uac_control);
    }

    #[test]
    fn peer_tag_policy_admin_registry_does_not_elevate_named_options_or_allow_activation() {
        let _console = store::simulated::Service::start(Some(ALICE));
        for permission in [
            HostPermission::Hevc(true),
            HostPermission::Curtain(true),
            HostPermission::AutoLock(true),
            HostPermission::GhostPointer(false),
            HostPermission::DisarmAt(Some(now_unix() + 600)),
        ] {
            let (dir, manager) = temp_manager("tag-first-option");
            let policy = tag_policy(&["tag:ops"]);
            Admin
                .with_request(|| manager.store.change_peer_tag_policy(&policy))
                .unwrap();
            done(ALICE.with_request(|| manager.set_permission(permission)));
            let (owner, saved) = manager.store.scoped_config().unwrap().unwrap();
            assert!(owner == Admin && !saved.enabled && !saved.pre_login_access_enabled);
            assert_unauthorized_reason(
                ALICE.with_request(|| {
                    manager.set_enabled_with(true, None, || panic!("not the owner"))
                }),
                "administrator required for host configuration",
            );
            assert_eq!(manager.store.peer_tag_policy().unwrap(), policy);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn peer_tag_policy_admin_registry_never_promotes_an_existing_console_host() {
        let console = store::simulated::Service::start(Some(ALICE));
        let _registry = store::simulated::UacControl::start(None);
        let (dir, initial) = temp_manager("tag-console-owner");
        let mut expected = HostConfig {
            options: ServiceHostOptions {
                auto_lock_on_disconnect: true,
                allow_ghost_pointer: false,
                ..store::default_host_options()
            },
            ..HostConfig::default()
        };
        initial
            .store
            .save_config_in_scope(ALICE, &expected)
            .unwrap();
        let policy = tag_policy(&["tag:ops"]);
        Admin
            .with_request(|| initial.store.change_peer_tag_policy(&policy))
            .unwrap();
        let manager = HostManager::new(initial.store.clone());
        let Response::HostSnapshot {
            settings_scope: HostSettingsScope::User,
            state: Some(shown),
            options: Some(was),
            ..
        } = ALICE.with_request(|| manager.get_host_snapshot())
        else {
            panic!("the console's host scope takes precedence over the tag owner");
        };
        assert_eq!(*was, expected.options);
        expected.options.share_clipboard_to_viewer = !was.share_clipboard_to_viewer;
        let apply = |who: SettingsScope, state| {
            who.with_request(|| {
                manager.answer(&Request::SetHostOptions {
                    options: expected.options.clone(),
                    was: Some((*was).clone()),
                    state,
                })
            })
        };
        assert_state_changed(apply(Admin, Some(shown)));
        console.switch(Some(BOB));
        assert_unauthorized_reason(
            apply(BOB, None),
            "host configuration belongs to another account",
        );
        assert_eq!(manager.store.load_config().unwrap().options, *was);
        console.switch(Some(ALICE));
        done(apply(ALICE, None));
        let (owner, saved) = manager.store.scoped_config().unwrap().unwrap();
        assert!(owner == ALICE);
        assert_eq!(saved, expected);
        assert_eq!(manager.store.peer_tag_policy().unwrap(), policy);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn peer_tag_policy_keeps_its_owner_before_hosting_and_across_console_changes() {
        for unbound in [false, true] {
            let console = store::simulated::Service::start(Some(ALICE));
            let (dir, manager) = temp_manager("tag-first-owner");
            let store = &manager.store;
            let file = dir.join("host_config.json");
            if unbound {
                let mut old = HostConfig {
                    enabled: true,
                    ..HostConfig::default()
                };
                old.options.allow_ghost_pointer = false;
                store
                    .save_config_in_scope(SettingsScope::Unbound, &old)
                    .unwrap();
            }
            let original = std::fs::read(&file).ok();
            assert_eq!(original.is_some(), unbound);
            let policy = tag_policy(&["tag:ops", "tag:help"]);
            done(ALICE.with_request(|| save_tags(&manager, &policy, || Some(tag_network()))));
            assert_eq!(std::fs::read(&file).ok(), original);
            assert!(!manager.is_enabled());

            console.switch(Some(BOB));
            let restarted = HostManager::new(store.clone());
            let disable = Request::SetPeerTagPolicy {
                policy: PeerTagPolicy::default(),
            };
            let clear = || restarted.answer(&disable);
            assert_unauthorized(BOB.with_request(clear));
            assert_unauthorized(
                BOB.with_request(|| save_tags(&restarted, &policy, || panic!("not the owner"))),
            );
            BOB.with_request(|| {
                assert_unauthorized(
                    restarted.set_enabled_with(true, None, || panic!("not the owner")),
                );
                let mut options = store::default_host_options();
                options.auto_lock_on_disconnect = !options.auto_lock_on_disconnect;
                assert_unauthorized(restarted.set_host_options(options));
                assert_unauthorized(restarted.set_permission(HostPermission::Hevc(true)));
            });
            assert_eq!(store.peer_tag_policy().unwrap(), policy);
            let next = tag_policy(&["tag:ops"]);
            done(Admin.with_request(|| save_tags(&restarted, &next, || Some(tag_network()))));
            assert_unauthorized(BOB.with_request(clear));
            console.switch(Some(ALICE));
            done(ALICE.with_request(clear));
            assert_eq!(std::fs::read(&file).ok(), original);
            assert!(!restarted.is_enabled());
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn peer_tag_policy_inactive_registry_keeps_its_binding_and_owner() {
        let console = store::simulated::Service::start(Some(ALICE));
        let (dir, manager) = temp_manager("tag-inactive-owner");
        let active = tag_policy(&["tag:ops"]);
        let dormant = PeerTagPolicy {
            inactive_tags: active.tags.clone(),
            ..active.clone()
        };
        ALICE.with_request(|| {
            assert_state_changed(save_tags(&manager, &dormant, || None));
            done(save_tags(&manager, &active, || Some(tag_network())));
            done(save_tags(&manager, &dormant, || panic!("same saved scope")));
            assert_state_changed(save_tags(&manager, &active, || None));
        });
        let restarted = HostManager::new(manager.store.clone());
        let (owner, saved) = restarted.store.scoped_peer_tag_policy().unwrap();
        assert!(owner == Some(ALICE));
        assert_eq!(saved, dormant);
        assert!(owner_of(&restarted).is_none());
        console.switch(Some(BOB));
        BOB.with_request(|| {
            assert_unauthorized(save_tags(&restarted, &active, || panic!("not the owner")));
            assert_unauthorized(restarted.set_enabled_with(true, None, || panic!("not the owner")));
        });
        console.switch(Some(ALICE));
        done(ALICE.with_request(|| save_tags(&restarted, &active, || Some(tag_network()))));
        assert_eq!(restarted.store.peer_tag_policy().unwrap(), active);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn peer_tag_policy_a_concurrent_toggle_cannot_be_undone_by_a_slow_probe() {
        let (dir, manager) = temp_manager("tag-concurrent-toggle");
        let mut requested = tag_policy(&["tag:ops", "tag:help"]);
        manager.store.change_peer_tag_policy(&requested).unwrap();
        let mut narrower = requested.clone();
        narrower.inactive_tags.push("tag:help".into());
        requested.blocked_tags.push("tag:guest".into());
        assert_state_changed(save_tags(&manager, &requested, || {
            manager.store.change_peer_tag_policy(&narrower).unwrap();
            Some(tag_network())
        }));
        assert_eq!(manager.store.peer_tag_policy().unwrap(), narrower);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn peer_tag_policy_saved_during_activation_fences_a_foreign_host_claim() {
        let console = store::simulated::Service::start(Some(BOB));
        let (dir, manager) = temp_manager("tag-owner-during-start");
        let policy = tag_policy(&["tag:ops"]);
        let activation = BOB.with_request(|| {
            manager.set_enabled_with(true, None, || {
                console.switch(Some(ALICE));
                done(ALICE.with_request(|| save_tags(&manager, &policy, || Some(tag_network()))));
                console.switch(Some(BOB));
                Ok(None)
            })
        });
        assert_unauthorized(activation);
        assert!(!manager.is_enabled());
        done(BOB.with_request(|| manager.set_enabled_with(false, None, || panic!("stopping"))));
        assert!(owner_of(&manager).is_none());
        assert_eq!(manager.store.peer_tag_policy().unwrap(), policy);

        console.switch(Some(ALICE));
        done(ALICE.with_request(|| manager.set_enabled_with(true, None, || Ok(None))));
        assert!(owner_of(&manager) == Some(ALICE));
        done(ALICE.with_request(|| {
            save_tags(&manager, &PeerTagPolicy::default(), || panic!("clearing"))
        }));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn peer_tag_policy_with_already_split_owners_is_recoverable_only_by_admin() {
        let console = store::simulated::Service::start(Some(ALICE));
        let (dir, manager) = temp_manager("tag-split-owner");
        let policy = tag_policy(&["tag:ops"]);
        done(ALICE.with_request(|| save_tags(&manager, &policy, || Some(tag_network()))));
        manager
            .store
            .save_config_in_scope(BOB, &HostConfig::default())
            .unwrap();
        let clear = || save_tags(&manager, &PeerTagPolicy::default(), || panic!("clearing"));
        assert_unauthorized(ALICE.with_request(clear));
        console.switch(Some(BOB));
        assert_unauthorized(BOB.with_request(clear));
        assert_eq!(manager.store.peer_tag_policy().unwrap(), policy);
        done(Admin.with_request(clear));
        assert!(!manager.store.peer_tag_policy().unwrap().is_restricted());
        assert!(owner_of(&manager) == Some(BOB));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn peer_tag_policy_requires_a_live_unlock_even_for_noop_or_delayed_requests() {
        as_user(|| {
            let (dir, manager) = locked_manager("tag-lock");
            let request = Request::SetPeerTagPolicy {
                policy: PeerTagPolicy::default(),
            };
            assert_unauthorized(manager.answer(&request));
            assert!(unlock_with_pin(&manager));
            let policy = tag_policy(&["tag:ops"]);
            assert_unauthorized(save_tags(&manager, &policy, || {
                manager.lock_settings();
                Some(tag_network())
            }));
            assert!(!manager.store.peer_tag_policy().unwrap().is_restricted());
            let _ = std::fs::remove_dir_all(dir);
        });
    }

    #[test]
    fn peer_tag_policy_is_not_committed_during_service_exit() {
        for stop_in_probe in [true, false] {
            let (dir, manager) = temp_manager("tag-shutdown");
            let before = tag_policy(&["tag:ops", "tag:help"]);
            manager.store.change_peer_tag_policy(&before).unwrap();
            let next = tag_policy(&["tag:ops"]);
            let request = Request::SetPeerTagPolicy {
                policy: next.clone(),
            };
            let probed = Cell::new(false);
            let reply = manager.set_peer_tag_policy_with(
                &next,
                || {
                    let grant = manager.authorize_settings_request(&request);
                    if probed.get() {
                        // Exit published stop and is now waiting for lifecycle.
                        manager.stop_flag.store(true, Ordering::Release);
                    }
                    grant
                },
                || {
                    probed.set(true);
                    if stop_in_probe {
                        manager.stop_for_service_exit();
                    }
                    Some(tag_network())
                },
            );
            assert_unauthorized(reply);
            assert_eq!(manager.store.peer_tag_policy().unwrap(), before);
            assert!(manager
                .store
                .read_security_log(now_unix())
                .unwrap()
                .is_empty());
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn peer_tag_policy_probe_does_not_delay_disarm_and_late_changes_only_narrow() {
        let (dir, manager) = temp_manager("tag-expiry");
        let deadline = now_unix() + 600;
        let mut cfg = manager.store.load_config().unwrap();
        cfg.enabled = true;
        cfg.options.host_disarm_at_unix = Some(deadline);
        manager.store.save_config(&cfg).unwrap();
        *manager.config.lock().unwrap() = cfg;
        let policy = tag_policy(&["tag:ops", "tag:help"]);
        done(save_tags(&manager, &policy, || {
            assert!(manager.transition.try_lock().is_ok());
            assert!(manager.lifecycle.try_lock().is_ok());
            assert!(manager.config.try_lock().is_ok());
            assert!(manager.worker.try_lock().is_ok());
            manager.check_disarm(deadline);
            Some(tag_network())
        }));
        assert!(!manager.store.load_config().unwrap().enabled);
        let late = |next: &PeerTagPolicy| {
            crate::caller::while_asked(
                || false,
                || save_tags(&manager, next, || Some(tag_network())),
            )
        };
        let narrower = tag_policy(&["tag:ops"]);
        done(late(&narrower));
        for next in [policy, tag_policy(&["tag:other"]), PeerTagPolicy::default()] {
            assert!(matches!(late(&next), Response::Error { .. }));
            assert_eq!(manager.store.peer_tag_policy().unwrap(), narrower);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn peer_tag_policy_cannot_carry_a_local_grant_into_a_new_session() {
        let (dir, manager) = temp_manager("tag-session");
        let viewer = test_remote_session();
        let connected = AtomicBool::new(false);
        let verified = AtomicBool::new(true);
        let unverified = ActiveSessionInfo {
            dns_suffix: None,
            ..viewer.clone()
        };
        let saved = tag_policy(&["tag:ops", "tag:help"]);
        manager.store.change_peer_tag_policy(&saved).unwrap();
        let seen = capture_commands_from(
            &manager,
            |cmd| match cmd {
                WorkerCommand::GetSnapshot => {
                    let current = if verified.load(Ordering::Acquire) {
                        &viewer
                    } else {
                        &unverified
                    };
                    snapshot(connected.load(Ordering::Acquire).then_some(current))
                }
                _ => snapshot_or_ack(cmd, None),
            },
            || {
                // A narrower policy would pass both gates in isolation, but
                // the viewer did not own the grant that began this change.
                assert_state_changed(save_tags(&manager, &tag_policy(&["tag:ops"]), || {
                    connected.store(true, Ordering::Release);
                    Some(tag_network())
                }));
                // Even without a session change the second check must reject
                // an otherwise allowed edit if the worker lost its proof.
                assert_unauthorized_reason(
                    save_tags(&manager, &tag_policy(&["tag:ops"]), || {
                        verified.store(false, Ordering::Release);
                        Some(tag_network())
                    }),
                    "settings locked: remote session cannot escalate own trust",
                );
                assert!(!verified.load(Ordering::Acquire));
                assert_eq!(manager.store.peer_tag_policy().unwrap(), saved);
                connected.store(false, Ordering::Release);
                done(manager.answer(&Request::SetPeerTagPolicy {
                    policy: PeerTagPolicy::default(),
                }));
            },
        );
        let mut changes = seen
            .iter()
            .filter(|cmd| !matches!(cmd, WorkerCommand::GetSnapshot));
        assert_eq!(changes.next(), Some(&WorkerCommand::EnforcePeerTagPolicy));
        assert!(changes.next().is_none());
        assert!(!manager.store.peer_tag_policy().unwrap().is_restricted());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn peer_tag_policy_is_committed_before_worker_ipc_and_audited_even_on_negative_ack() {
        let (dir, manager) = temp_manager("tag-sync");
        let store = &manager.store;
        let viewer = test_remote_session();
        let access = &manager.settings_access;
        let scope = SettingsScope::LocalUser;
        store.save_pin(&some_pin()).unwrap();
        store
            .change_peer_tag_policy(&tag_policy(&["tag:ops", "tag:help"]))
            .unwrap();
        let lease = || {
            access
                .access_snapshot(store, scope, Some(&viewer))
                .lease_active
        };
        access
            .unlock(store, scope, Some(&viewer), Some("739154"), None)
            .unwrap();
        let next = PeerTagPolicy {
            inactive_tags: vec!["tag:help".into()],
            ..tag_policy(&["tag:ops", "tag:help"])
        };
        let seen = capture_commands_from(
            &manager,
            |cmd| {
                if matches!(cmd, WorkerCommand::GetSnapshot) {
                    return snapshot(Some(&viewer));
                }
                assert_eq!(*cmd, WorkerCommand::EnforcePeerTagPolicy);
                assert_eq!(store.peer_tag_policy().unwrap(), next);
                WorkerReply::Ack {
                    ok: false,
                    detail: String::new(),
                }
            },
            || {
                let probe = || Some(tag_network());
                done(save_tags(
                    &manager,
                    &tag_policy(&["tag:help", "tag:ops"]),
                    probe,
                ));
                assert!(lease());
                assert_unauthorized(manager.answer(&Request::SetPeerTagPolicy {
                    policy: PeerTagPolicy::default(),
                }));
                assert!(lease());
                assert!(matches!(
                    save_tags(&manager, &next, probe),
                    Response::Error {
                        code: ErrorCode::Internal,
                        ..
                    }
                ));
            },
        );
        assert_eq!(seen.last(), Some(&WorkerCommand::EnforcePeerTagPolicy));
        assert!(!lease());
        assert!(manager.worker_gone());
        let reopened = HostStore::for_dir(dir.clone(), false);
        assert_eq!(reopened.peer_tag_policy().unwrap(), next);
        let entries = store.read_security_log(now_unix()).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].event, "peerTagPolicyChanged");
        assert_eq!(entries[0].detail, "restricted");
        assert_eq!(entries[1].event, "settingsBlockedRemote");
        for entry in entries {
            assert!(entry.peer_id.is_empty());
            assert!(entry.peer_name.is_empty());
            assert!(entry.peer_ip.is_empty());
            assert!(entry.session_id.is_none());
            assert!(!entry.detail.contains("tag:"));
            assert!(!entry.detail.contains(&next.network));
            assert!(!entry.detail.contains(&next.dns_suffix));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn strict_default_and_lost_trust_enforce_the_effective_policy_on_the_worker() {
        let (dir, manager) = temp_manager("default-policy-enforce");
        let rule = |policy| {
            manager.set_peer_inbound_policy(
                "home.ts.net",
                "peer-a",
                "OFFICE",
                "100.64.1.10",
                policy,
            )
        };
        let ok = |response: Response| assert!(matches!(response, Response::Ack { ok: true, .. }));
        let peer_command = |policy| WorkerCommand::EnforcePeerPolicy {
            network: "home.ts.net".into(),
            peer_id: "peer-a".into(),
            policy,
        };
        let seen = capture_commands(&manager, || {
            ok(rule(PeerInboundPolicy::Trusted));
            ok(manager.set_default_inbound_policy(DefaultInboundPolicy::AllowlistOnly));
            ok(rule(PeerInboundPolicy::Default));
            ok(rule(PeerInboundPolicy::AlwaysApprove));
            ok(rule(PeerInboundPolicy::Trusted));
            ok(manager.set_default_inbound_policy(DefaultInboundPolicy::AlwaysApprove));
            ok(rule(PeerInboundPolicy::Default));
            ok(manager.set_default_inbound_policy(DefaultInboundPolicy::AllowAll));
        });
        assert_eq!(
            seen,
            [
                WorkerCommand::EnforceDefaultPolicy,
                peer_command(EffectiveInboundPolicy::Blocked),
                peer_command(EffectiveInboundPolicy::Blocked),
                WorkerCommand::EnforceDefaultPolicy,
                peer_command(EffectiveInboundPolicy::AlwaysApprove),
            ]
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn strict_default_reaches_the_worker_even_when_grants_cannot_be_revoked() {
        let (dir, manager) = temp_manager("default-policy-damaged");
        std::fs::write(dir.join("remembered-host.bin"), b"corrupted-grants").unwrap();
        let seen = capture_commands(&manager, || {
            assert!(matches!(
                manager.set_default_inbound_policy(DefaultInboundPolicy::AllowlistOnly),
                Response::Error { .. }
            ));
        });
        assert_eq!(seen, [WorkerCommand::EnforceDefaultPolicy]);
        assert_eq!(
            manager.store.default_inbound_policy().unwrap(),
            DefaultInboundPolicy::AllowlistOnly
        );
        // An unreadable policy can be neither relaxed nor reported as saved.
        std::fs::write(dir.join("peer-policy.bin"), b"corrupted").unwrap();
        assert!(matches!(
            manager.set_default_inbound_policy(DefaultInboundPolicy::AllowAll),
            Response::Error { .. }
        ));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn worker_launch_desktops_prioritize_winlogon_before_login() {
        assert_eq!(
            worker_launch_desktops(false),
            [r"winsta0\winlogon", r"winsta0\default"]
        );
        assert_eq!(
            worker_launch_desktops(true),
            [r"winsta0\default", r"winsta0\winlogon"]
        );
    }

    #[test]
    fn pre_login_access_requires_admin_and_pin_and_promotes_and_demotes_cleanly() {
        // Exercise system-store scope authorization rules via injected closures.
        // The Admin caller selects them. The user store keeps device I/O working.
        let (dir, mut manager) = temp_manager("prelogin-lifecycle");
        let user_a = Console([1; 32]);
        let user_b = Console([2; 32]);
        let pin = PinCredential::from_pin("849271").unwrap();

        // 1. Non-admin console caller is always rejected.
        let denied = manager.set_pre_login_access_with(
            true,
            || Ok(user_a),
            || Ok(None),
            || Ok(Some((user_a, pin.clone()))),
            || Some(user_a),
            |_, _| panic!("must not save"),
            |_, _| panic!("must not save"),
            false,
            || true,
            |_| panic!("must not write policy"),
            || Ok(None),
        );
        assert_unauthorized(denied);

        // 2. Admin caller with NO PIN is rejected cleanly.
        let no_pin = manager.set_pre_login_access_with(
            true,
            || Ok(Admin),
            || Ok(None),
            || Ok(None),
            || Some(user_a),
            |_, _| panic!("must not save"),
            |_, _| panic!("must not save"),
            true,
            || true,
            |_| panic!("must not write policy"),
            || Ok(None),
        );
        assert_unauthorized(no_pin);

        // 3. Admin caller CANNOT promote another inactive user's Console PIN.
        let wrong_user_pin = manager.set_pre_login_access_with(
            true,
            || Ok(Admin),
            || Ok(None),
            || Ok(Some((user_b, pin.clone()))),
            || Some(user_a),
            |_, _| panic!("must not promote foreign console PIN"),
            |_, _| panic!("must not save"),
            true,
            || true,
            |_| panic!("must not write policy"),
            || Ok(None),
        );
        assert_unauthorized(wrong_user_pin);

        // 4. Enabling records provenance (origin=Console(user_a), prev_uac=false),
        //    rolls back UAC policy if save_pin or save_config fails (P2-2).
        let mut policy_writes = Vec::new();
        let failed_pin_save = manager.set_pre_login_access_with(
            true,
            || Ok(Admin),
            || Ok(Some((user_a, HostConfig::default()))),
            || Ok(Some((user_a, pin.clone()))),
            || Some(user_a),
            |_, _| Err(ServiceError::Win32("disk full".into())),
            |_, _| panic!("must not save config after pin save error"),
            true,
            || false,
            |v| {
                policy_writes.push(v);
                Ok(())
            },
            || Ok(None),
        );
        assert!(matches!(failed_pin_save, Response::Error { .. }));
        assert_eq!(
            policy_writes,
            vec![true, false],
            "UAC policy must roll back to false when save_pin fails"
        );

        let mut pin_writes = Vec::new();
        policy_writes.clear();
        let failed_cfg_save = manager.set_pre_login_access_with(
            true,
            || Ok(Admin),
            || Ok(Some((user_a, HostConfig::default()))),
            || Ok(Some((user_a, pin.clone()))),
            || Some(user_a),
            |s, _| {
                pin_writes.push(s);
                Ok(())
            },
            |_, _| Err(ServiceError::Win32("disk full".into())),
            true,
            || false,
            |v| {
                policy_writes.push(v);
                Ok(())
            },
            || Ok(None),
        );
        assert!(matches!(failed_cfg_save, Response::Error { .. }));
        assert!(pin_writes == vec![Admin, user_a]);
        assert_eq!(
            policy_writes,
            vec![true, false],
            "UAC policy and PIN scope must both roll back when save_config fails"
        );

        // 5. Happy path promotion: Console(user_a) + prev UAC=false -> Admin with origin & prev_uac recorded.
        let mut saved_pin: Option<(SettingsScope, PinCredential)> = None;
        let mut saved_cfg: Option<(SettingsScope, HostConfig)> = None;
        let mut uac_written = Vec::new();
        let mut existing = HostConfig::default();
        existing.options.allow_uac_control = false;
        existing.options.allow_hevc = false;
        let ok = manager.set_pre_login_access_with(
            true,
            || Ok(Admin),
            || Ok(Some((user_a, existing.clone()))),
            || Ok(Some((user_a, pin.clone()))),
            || Some(user_a),
            |s, p| {
                saved_pin = Some((s, p.clone()));
                Ok(())
            },
            |s, c| {
                saved_cfg = Some((s, c.clone()));
                Ok(())
            },
            true,
            || false,
            |v| {
                uac_written.push(v);
                Ok(())
            },
            || Ok(None),
        );
        assert!(matches!(ok, Response::Ack { ok: true, .. }));
        assert_eq!(uac_written, vec![true]);
        assert!(saved_pin.as_ref().map(|(s, _)| *s) == Some(Admin));
        let (cfg_scope, cfg_val) = saved_cfg.clone().unwrap();
        assert!(cfg_scope == Admin);
        assert!(cfg_val.enabled);
        assert!(cfg_val.pre_login_access_enabled);
        assert_eq!(
            cfg_val.pre_login_origin,
            Some(PreLoginOrigin::Console([1; 32]))
        );
        assert_eq!(cfg_val.pre_login_prev_uac, Some(false));
        assert!(cfg_val.options.allow_uac_control);
        assert!(!cfg_val.options.allow_hevc);

        // 6. Disabling while ORIGINAL owner user_a is active demotes Admin -> Console(user_a)
        //    and restores prev_uac (false).
        let mut demoted_pin: Option<SettingsScope> = None;
        let mut demoted_cfg: Option<(SettingsScope, HostConfig)> = None;
        let mut restored_uac_writes = Vec::new();
        let off = manager.set_pre_login_access_with(
            false,
            || Ok(Admin),
            || Ok(saved_cfg.clone()),
            || Ok(saved_pin.clone()),
            || Some(user_a),
            |s, _| {
                demoted_pin = Some(s);
                Ok(())
            },
            |s, c| {
                demoted_cfg = Some((s, c.clone()));
                Ok(())
            },
            true,
            || true,
            |v| {
                restored_uac_writes.push(v);
                Ok(())
            },
            || Ok(None),
        );
        assert!(matches!(off, Response::Ack { ok: true, .. }));
        assert!(demoted_pin == Some(user_a));
        assert_eq!(restored_uac_writes, vec![false]);
        let (off_scope, off_val) = demoted_cfg.unwrap();
        assert!(off_scope == user_a);
        assert!(!off_val.pre_login_access_enabled);
        assert_eq!(off_val.pre_login_origin, None);
        assert_eq!(off_val.pre_login_prev_uac, None);
        assert!(!off_val.options.allow_uac_control);

        // 7. P1-1: Admin(origin=user_a) disabled while DIFFERENT user B is logged in MUST NEVER
        //    transfer config or PIN to user B; stays Admin + enabled=false!
        let mut b_cfg: Option<(SettingsScope, HostConfig)> = None;
        let off_by_b = manager.set_pre_login_access_with(
            false,
            || Ok(Admin),
            || Ok(saved_cfg.clone()),
            || Ok(saved_pin.clone()),
            || Some(user_b),
            |_, _| panic!("must NEVER demote user A's Admin PIN to user B"),
            |s, c| {
                b_cfg = Some((s, c.clone()));
                Ok(())
            },
            true,
            || true,
            |_| Ok(()),
            || Ok(None),
        );
        assert!(matches!(off_by_b, Response::Ack { ok: true, .. }));
        let (b_scope, b_val) = b_cfg.unwrap();
        assert!(b_scope == Admin);
        assert!(!b_val.enabled);
        assert!(!b_val.pre_login_access_enabled);
        assert_eq!(b_val.pre_login_origin, None);

        // 8. P1-1: Admin(origin=Admin) disabled while user B is logged in stays Admin
        //    (never transfers to B), clears pre_login_access_enabled, restores prev_uac.
        let admin_orig_cfg = HostConfig {
            enabled: true,
            pre_login_access_enabled: true,
            pre_login_origin: Some(PreLoginOrigin::Admin),
            pre_login_prev_uac: Some(true),
            options: store::default_host_options(),
        };
        *manager.config.lock().unwrap() = admin_orig_cfg.clone();
        let mut admin_off_cfg: Option<(SettingsScope, HostConfig)> = None;
        let off_admin_orig = manager.set_pre_login_access_with(
            false,
            || Ok(Admin),
            || Ok(Some((Admin, admin_orig_cfg.clone()))),
            || Ok(saved_pin.clone()),
            || Some(user_b),
            |_, _| panic!("must NEVER demote Admin-owned PIN to user B"),
            |s, c| {
                admin_off_cfg = Some((s, c.clone()));
                Ok(())
            },
            true,
            || true,
            |_| panic!("UAC unchanged so must not rewrite"),
            || Ok(None),
        );
        assert!(matches!(off_admin_orig, Response::Ack { ok: true, .. }));
        let (ao_scope, ao_val) = admin_off_cfg.unwrap();
        assert!(ao_scope == Admin);
        assert!(ao_val.enabled);
        assert!(!ao_val.pre_login_access_enabled);
        assert_eq!(ao_val.pre_login_origin, None);

        // 9. P1-1: If Admin changed the PIN after promotion (pre_login_origin == None),
        //    disabling while user_a is active MUST NOT return the new Admin PIN to user_a!
        let mut post_pin_change_cfg = cfg_val.clone();
        post_pin_change_cfg.pre_login_origin = None;
        let mut ppc_out: Option<(SettingsScope, HostConfig)> = None;
        let off_after_pin_change = manager.set_pre_login_access_with(
            false,
            || Ok(Admin),
            || Ok(Some((Admin, post_pin_change_cfg))),
            || Ok(saved_pin.clone()),
            || Some(user_a),
            |_, _| panic!("must NEVER demote Admin PIN after Admin changed PIN"),
            |s, c| {
                ppc_out = Some((s, c.clone()));
                Ok(())
            },
            true,
            || true,
            |_| Ok(()),
            || Ok(None),
        );
        assert!(matches!(
            off_after_pin_change,
            Response::Ack { ok: true, .. }
        ));
        let (ppc_scope, ppc_val) = ppc_out.unwrap();
        assert!(ppc_scope == Admin);
        assert!(!ppc_val.enabled);
        assert!(!ppc_val.pre_login_access_enabled);

        // 10. P1-1: Disabling on Console(A)+B, Console(A)+None, Unbound+B, None, or
        //     already-disabled Admin is strictly a no-op (zero writes, idempotent Ack).
        let console_a_cfg = Some((
            user_a,
            HostConfig {
                enabled: true,
                ..Default::default()
            },
        ));
        let unbound_cfg = Some((
            SettingsScope::Unbound,
            HostConfig {
                enabled: true,
                pre_login_access_enabled: true,
                ..Default::default()
            },
        ));
        let disabled_admin_cfg = Some((
            Admin,
            HostConfig {
                enabled: true,
                ..Default::default()
            },
        ));
        for (stored, active) in [
            (console_a_cfg.clone(), Some(user_b)),
            (console_a_cfg, None),
            (unbound_cfg, Some(user_b)),
            (disabled_admin_cfg, Some(user_a)),
            (None, Some(user_b)),
        ] {
            let noop = manager.set_pre_login_access_with(
                false,
                || Ok(Admin),
                || Ok(stored.clone()),
                || Ok(saved_pin.clone()),
                || active,
                |_, _| panic!("idempotent off must NEVER touch PIN"),
                |_, _| panic!("idempotent off must NEVER touch config"),
                true,
                || true,
                |_| panic!("idempotent off must NEVER touch UAC policy"),
                || Ok(None),
            );
            assert!(matches!(noop, Response::Ack { ok: true, .. }));
        }

        // 11. Disabling with NO active console user stops hosting cleanly under Admin.
        let mut no_console_cfg: Option<(SettingsScope, HostConfig)> = None;
        let off_no_console = manager.set_pre_login_access_with(
            false,
            || Ok(Admin),
            || Ok(saved_cfg.clone()),
            || Ok(saved_pin.clone()),
            || None,
            |_, _| panic!("no console demotion when active_console is None"),
            |s, c| {
                no_console_cfg = Some((s, c.clone()));
                Ok(())
            },
            true,
            || true,
            |_| Ok(()),
            || Ok(None),
        );
        assert!(matches!(off_no_console, Response::Ack { ok: true, .. }));
        let (nc_scope, nc_val) = no_console_cfg.unwrap();
        assert!(nc_scope == Admin);
        assert!(!nc_val.enabled);
        assert!(!nc_val.pre_login_access_enabled);

        // 12. P2-7: Refresh cooldown coalesces repeated forced probes within 2s.
        //     Only a system store probes.
        manager.store = HostStore::for_dir(dir.clone(), true);
        let mut probe_calls = 0usize;
        let t0 = Instant::now();
        let s1 = manager.cached_tailscale_unattended_with(true, t0, || {
            probe_calls += 1;
            TailscaleUnattendedState::Enabled
        });
        assert_eq!(s1, TailscaleUnattendedState::Enabled);
        assert_eq!(probe_calls, 1);
        let s2 =
            manager.cached_tailscale_unattended_with(true, t0 + Duration::from_millis(500), || {
                probe_calls += 1;
                TailscaleUnattendedState::Disabled
            });
        assert_eq!(s2, TailscaleUnattendedState::Enabled);
        assert_eq!(
            probe_calls, 1,
            "forced refresh within 2s cooldown must reuse cache"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pre_login_off_retires_grants_only_when_it_also_stops_hosting() {
        use crate::{DeviceAttempt, DeviceSession};
        use tailnet_desk_tailnet::VerifiedPeer;
        let now = 1_800_000_000;
        let peer = VerifiedPeer {
            peer_id: "viewer".into(),
            tailnet_name: "example.test".into(),
            tags: Vec::new(),
            tags_verified: true,
            tailscale_ip: "100.64.1.2".parse().unwrap(),
            host_name: "Example".into(),
            dns_name: String::new(),
            verified_at_unix: now,
            ttl_secs: 300,
        };
        let user_a = Console([1; 32]);
        let user_b = Console([2; 32]);
        let from_a = Some(PreLoginOrigin::Console([1; 32]));
        let pin = PinCredential::from_pin("849271").unwrap();
        // (origin, active user, hosting before, hosting after)
        for (origin, active, before, after) in [
            (from_a, Some(user_b), true, false),
            (from_a, None, true, false),
            (None, Some(user_a), true, false),
            (from_a, Some(user_b), false, false),
            (from_a, Some(user_a), true, true),
            (Some(PreLoginOrigin::Admin), Some(user_b), true, true),
        ] {
            let (dir, manager) = temp_manager("prelogin-grants");
            manager.store.set_remember_policy(true).unwrap();
            let stored = HostConfig {
                enabled: before,
                pre_login_access_enabled: true,
                pre_login_origin: origin,
                pre_login_prev_uac: Some(true),
                options: store::default_host_options(),
            };
            *manager.config.lock().unwrap() = stored.clone();
            let grant = DeviceSession::default();
            DeviceAttempt::prepare(
                manager.store.clone(),
                &peer,
                Some("host"),
                &"f".repeat(64),
                false,
                now,
            )
            .unwrap()
            .offer(now)
            .unwrap()
            .accept(&grant, [1; 32], now)
            .unwrap();
            assert!(grant.permits_resume(now));

            let disable = || {
                let off = manager.set_pre_login_access_with(
                    false,
                    || Ok(Admin),
                    || Ok(Some((Admin, stored))),
                    || Ok(Some((Admin, pin.clone()))),
                    || active,
                    |_, _| Ok(()),
                    |_, next| {
                        assert_eq!(next.enabled, after);
                        Ok(())
                    },
                    false,
                    || true,
                    |_| panic!("UAC unchanged so must not rewrite"),
                    || Ok(None),
                );
                assert!(matches!(off, Response::Ack { ok: true, .. }));
            };
            let commands = if before {
                capture_commands(&manager, disable)
            } else {
                disable();
                Vec::new()
            };
            let stops = commands
                .iter()
                .filter(|c| matches!(c, WorkerCommand::Shutdown { .. }))
                .count();
            assert_eq!(stops, usize::from(before && !after));
            assert_eq!(manager.is_enabled(), after);
            assert_eq!(grant.permits_resume(now), after);
            let devices = manager.store.device_access(now).unwrap();
            assert!(devices.enabled);
            assert_eq!(devices.devices.len(), usize::from(after));
            {
                let transition = manager.transition.lock().unwrap();
                assert_eq!(transition.generation, u64::from(!after));
                assert!(!transition.pending_reset);
            }
            let log = manager.store.read_security_log(now_unix()).unwrap();
            let count = |event: &str| log.iter().filter(|e| e.event == event).count();
            assert_eq!(count("preLoginChanged"), 1);
            assert_eq!(count("hostDisabled"), usize::from(before && !after));

            // Turning hosting back on must not revive the old approval.
            assert!(matches!(
                manager.set_host_enabled(true),
                Response::Ack { ok: true, .. }
            ));
            assert_eq!(grant.permits_resume(now), after);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn pre_login_off_fences_grants_while_another_process_owns_the_book() {
        let (dir, manager) = temp_manager("prelogin-fence");
        manager.store.set_remember_policy(true).unwrap();
        let stored = HostConfig {
            enabled: true,
            pre_login_access_enabled: true,
            ..Default::default()
        };
        *manager.config.lock().unwrap() = stored.clone();
        let book = manager.store.invalidate_device_grants().unwrap();
        let off = manager.set_pre_login_access_with(
            false,
            || Ok(Admin),
            || Ok(Some((Admin, stored))),
            || Ok(None),
            || None,
            |_, _| panic!("must not touch the PIN"),
            |_, _| Ok(()),
            false,
            || false,
            |_| panic!("UAC unchanged so must not rewrite"),
            || Ok(None),
        );
        assert!(matches!(off, Response::Ack { ok: true, .. }));
        assert!(!manager.is_enabled());
        assert!(manager.store.device_reset_pending().unwrap());
        assert!(manager.store.device_access(0).is_err());
        drop(book);
        assert!(matches!(
            manager.set_host_enabled(true),
            Response::Ack { ok: true, .. }
        ));
        assert!(manager.store.device_access(0).unwrap().devices.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pre_login_snapshot_reflects_enabled_state_and_pin_requirement() {
        let (dir, manager) = temp_manager("prelogin-snap");
        let pin = PinCredential::from_pin("739152").unwrap();
        manager.store.save_pin(&pin).unwrap();
        let res = manager.set_pre_login_access(true);
        assert!(matches!(res, Response::Ack { ok: true, .. }));
        let snap = manager.get_host_snapshot();
        assert!(matches!(
            snap,
            Response::HostSnapshot {
                enabled: true,
                pre_login_access_enabled: true,
                allow_uac_control: true,
                allow_hevc: false,
                ..
            }
        ));
        // Clearing PIN immediately drops pre_login_access_enabled to false.
        assert!(matches!(
            manager.set_unattended_pin(false, None),
            Response::Ack { ok: true, .. }
        ));
        let snap2 = manager.get_host_snapshot();
        assert!(matches!(
            snap2,
            Response::HostSnapshot {
                pre_login_access_enabled: false,
                unattended_pin_configured: false,
                ..
            }
        ));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Another process has this lock of the store and keeps it.
    fn hold(dir: &std::path::Path, lock: &str) -> std::fs::File {
        let mut open = std::fs::OpenOptions::new();
        let open = open.read(true).write(true).create(true).truncate(false);
        let held = open.open(dir.join(lock)).unwrap();
        held.lock().unwrap();
        held
    }

    #[test]
    fn hosting_goes_off_although_a_change_of_the_sign_in_mode_waits() {
        use tailnet_desk_protocol::UnattendedAuthMode::PinOnly;
        // `owed`: a reset of the devices is still to be done, so the mode is saved at once.
        for owed in [false, true] {
            let (dir, manager) = temp_manager("mode-waits");
            let mut cfg = manager.store.load_config().unwrap();
            cfg.enabled = true;
            manager.store.save_config(&cfg).unwrap();
            *manager.config.lock().unwrap() = cfg;
            manager.transition.lock().unwrap().pending_reset = owed;
            let held = hold(&dir, "totp-otc.lock");
            std::thread::scope(|scope| {
                let (stopped, stop) = std::sync::mpsc::channel();
                let manager = &manager;
                let change = scope.spawn(|| manager.set_unattended_auth_mode(PinOnly));
                while manager.transition.try_lock().is_ok() && !change.is_finished() {
                    std::thread::yield_now();
                }
                scope.spawn(move || {
                    let answer = manager.set_host_enabled(false);
                    let _ = stopped.send(matches!(answer, Response::Ack { ok: true, .. }));
                });
                let ended = stop.recv_timeout(Duration::from_secs(30));
                // Nothing may wait any more before a failed check ends this test.
                held.unlock().unwrap();
                assert_eq!(ended, Ok(true), "{owed}");
                let refused = change.join().unwrap().unwrap_err();
                assert!(refused.is_not_now(), "{owed}: {refused}");
            });
            assert!(!manager.is_enabled() && !manager.store.load_config().unwrap().enabled);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_session_is_looked_at_again_if_its_protection_cannot_be_read() {
        let (dir, manager) = temp_manager("protection-unread");
        let normal = || {
            // Whatever is sent to this worker fails.
            drop(attach_test_worker(&manager, Duration::from_secs(3)));
            let normal = PeerInboundPolicy::default();
            manager.set_peer_inbound_policy("home.ts.net", "peer-a", "PC", "100.64.1.10", normal)
        };
        let answer = normal();
        assert!(
            matches!(answer, Response::Ack { ok: true, .. }),
            "{answer:?}"
        );
        let held = hold(&dir, "totp-otc.lock");
        let answer = normal();
        assert!(matches!(answer, Response::Error { .. }), "{answer:?}");
        drop((held, manager));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_change_is_made_although_the_security_log_cannot_be_written() {
        let (dir, manager) = temp_manager("log-waits");
        let held = hold(&dir, "security-log.lock");
        std::thread::scope(|scope| {
            let (done, change) = std::sync::mpsc::channel();
            let manager = &manager;
            scope.spawn(move || {
                let answer = manager.set_unattended_pin(true, Some("135790"));
                let _ = done.send(answer);
            });
            let answer = change.recv_timeout(Duration::from_secs(30));
            held.unlock().unwrap();
            let answer = answer.unwrap();
            assert!(
                matches!(answer, Response::Ack { ok: true, .. }),
                "{answer:?}"
            );
        });
        assert!(manager.store.has_pin());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_snapshot_never_takes_what_is_busy_for_off_or_missing() {
        const RPC_S_SERVER_UNAVAILABLE: u32 = 1722;
        let (dir, manager) = temp_manager("busy-snap");
        let pin = PinCredential::from_pin("739152").unwrap();
        manager.store.save_pin(&pin).unwrap();
        let on = manager.set_pre_login_access(true);
        assert!(matches!(on, Response::Ack { ok: true, .. }));
        let now = now_unix();
        manager.store.issue_one_time_code(1800, false, now).unwrap();
        // Walk every read without assuming a separate read for each snapshot field.
        let mut refused_read = false;
        for skip in 0.. {
            store::refused::decrypting_after(skip, 1, RPC_S_SERVER_UNAVAILABLE);
            let snapshot = manager.get_host_snapshot();
            let reached = store::refused::decrypting_again(1);
            match snapshot {
                Response::HostSnapshot {
                    unattended_pin_configured,
                    pre_login_access_enabled,
                    totp_status,
                    one_time_code_count,
                    ..
                } => {
                    assert!(
                        unattended_pin_configured && pre_login_access_enabled,
                        "{skip}"
                    );
                    assert!(totp_status.is_some() && one_time_code_count == 1, "{skip}");
                }
                answer => {
                    assert!(
                        reached && matches!(answer, Response::Error { .. }),
                        "{answer:?}"
                    );
                    refused_read = true;
                }
            }
            if !reached {
                break;
            }
        }
        assert!(
            refused_read,
            "a busy required record must refuse the snapshot"
        );
        // Nor does it make a change that was saved look like a failure.
        let (mut lock, mut saved_after_refusal) = (false, false);
        for skip in 0.. {
            lock = !lock;
            store::refused::decrypting_after(skip, 1, RPC_S_SERVER_UNAVAILABLE);
            let answer = manager.set_auto_lock_on_disconnect(lock);
            let reached = store::refused::decrypting_again(1);
            match &answer {
                Response::Ack { ok: true, .. } if reached => saved_after_refusal = true,
                Response::HostSnapshot {
                    auto_lock_on_disconnect,
                    ..
                } => assert_eq!(*auto_lock_on_disconnect, lock),
                Response::Error { .. } if reached => {}
                _ => panic!("{skip}: {answer:?}"),
            }
            let now = manager.store.load_config().unwrap().options;
            assert_eq!(
                now.auto_lock_on_disconnect == lock,
                !matches!(answer, Response::Error { .. }),
                "{skip}: {answer:?}"
            );
            lock = now.auto_lock_on_disconnect;
            if !reached {
                break;
            }
        }
        assert!(
            saved_after_refusal,
            "a failed refresh must preserve the save acknowledgment"
        );
        // Do not report a PIN or pre-login change before recovery is available.
        std::fs::write(dir.join("pin.json"), b"damaged").unwrap();
        for _ in 0..2 {
            assert!(matches!(
                manager.get_host_snapshot(),
                Response::Error { .. }
            ));
        }
        assert!(matches!(
            manager.get_host_snapshot(),
            Response::HostSnapshot {
                enabled: true,
                unattended_pin_configured: false,
                pre_login_access_enabled: false,
                settings_access: Some(access),
                ..
            } if access.gate == tailnet_desk_protocol::SettingsGateState::RecoveryRequired
        ));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pre_login_off_never_reenables_uac_after_explicit_admin_disable() {
        let (dir, manager) = temp_manager("prelogin-r1-uac");
        let user_a = Console([1; 32]);
        let _console = store::simulated::Service::start(Some(user_a));
        let pin = PinCredential::from_pin("849271").unwrap();

        // 1. Start with UAC = true, enable pre-login -> prev_uac = Some(true).
        let mut stored_cfg: Option<(SettingsScope, HostConfig)> = None;
        let mut stored_pin: Option<(SettingsScope, PinCredential)> = None;
        let on = manager.set_pre_login_access_with(
            true,
            || Ok(Admin),
            || Ok(Some((user_a, HostConfig::default()))),
            || Ok(Some((user_a, pin.clone()))),
            || Some(user_a),
            |s, p| {
                stored_pin = Some((s, p.clone()));
                Ok(())
            },
            |s, c| {
                stored_cfg = Some((s, c.clone()));
                Ok(())
            },
            true,
            || true,
            |_| Ok(()),
            || Ok(None),
        );
        assert!(matches!(on, Response::Ack { ok: true, .. }));
        assert_eq!(
            stored_cfg.as_ref().unwrap().1.pre_login_prev_uac,
            Some(true)
        );

        // 2. Admin explicitly disables UAC (uac_before becomes false), then disables pre-login.
        //    Disabling pre-login MUST keep UAC = false and NEVER write true!
        let mut final_cfg: Option<HostConfig> = None;
        let mut policy_writes = Vec::new();
        let off = manager.set_pre_login_access_with(
            false,
            || Ok(Admin),
            || Ok(stored_cfg.clone()),
            || Ok(stored_pin.clone()),
            || Some(user_a),
            |_, _| Ok(()),
            |_, c| {
                final_cfg = Some(c.clone());
                Ok(())
            },
            true,
            || false,
            |v| {
                policy_writes.push(v);
                Ok(())
            },
            || Ok(None),
        );
        assert!(matches!(off, Response::Ack { ok: true, .. }));
        assert!(
            policy_writes.is_empty(),
            "must not rewrite UAC policy back to true"
        );
        assert!(!final_cfg.unwrap().options.allow_uac_control);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn clearing_pin_restores_pre_login_prev_uac_false_on_config_and_policy() {
        let (dir, manager) = temp_manager("prelogin-r2-clear-pin");
        let wait = Duration::from_secs(3);
        let client = attach_test_worker(&manager, wait);
        let stop = &manager.stop_flag;
        let promoted = HostConfig {
            enabled: true,
            pre_login_access_enabled: true,
            pre_login_origin: Some(PreLoginOrigin::Console([1; 32])),
            pre_login_prev_uac: Some(false),
            options: store::default_host_options(),
        };
        let mut saved_cfg: Option<HostConfig> = None;
        let mut policy_writes = Vec::new();
        let mut pin_cleared = false;
        let mut received_cmds = Vec::new();

        std::thread::scope(|scope| {
            let rx = scope.spawn(|| {
                let mut cmds = Vec::new();
                for _ in 0..2 {
                    let req: Envelope<WorkerCommand> =
                        recv_worker_message(&client, stop, Some(wait)).unwrap();
                    cmds.push(req.body);
                    let body = WorkerReply::Ack {
                        ok: true,
                        detail: "ok".into(),
                    };
                    send_worker_message(&client, stop, &Envelope { seq: req.seq, body }, wait)
                        .unwrap();
                }
                cmds
            });
            let res = manager.set_unattended_pin_with(
                false,
                None,
                || Ok(Admin),
                || Ok(Some((Admin, promoted.clone()))),
                |_, c| {
                    saved_cfg = Some(c.clone());
                    Ok(())
                },
                |_| panic!("must not save pin on clear"),
                || {
                    pin_cleared = true;
                    Ok(())
                },
                true,
                || true,
                |v| {
                    policy_writes.push(v);
                    Ok(())
                },
            );
            assert!(matches!(res, Response::Ack { ok: true, .. }));
            received_cmds = rx.join().unwrap();
        });

        assert!(pin_cleared);
        assert_eq!(policy_writes, vec![false]);
        let cfg = saved_cfg.unwrap();
        assert!(!cfg.pre_login_access_enabled);
        assert_eq!(cfg.pre_login_origin, None);
        assert_eq!(cfg.pre_login_prev_uac, None);
        assert!(!cfg.options.allow_uac_control);
        assert!(matches!(
            received_cmds.as_slice(),
            [
                WorkerCommand::ReloadPin,
                WorkerCommand::UpdateOptions {
                    options,
                    retry_hevc: false,
                }
            ] if !options.allow_uac_control
        ));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn admin_pin_rotation_severs_pre_login_origin_before_save_pin_and_fails_closed() {
        let (dir, manager) = temp_manager("prelogin-r3-fail-closed");
        let promoted = HostConfig {
            enabled: true,
            pre_login_access_enabled: true,
            pre_login_origin: Some(PreLoginOrigin::Console([1; 32])),
            pre_login_prev_uac: Some(true),
            options: store::default_host_options(),
        };

        // 1. If severing pre_login_origin (save_config) fails, save_pin MUST NOT be called.
        let failed = manager.set_unattended_pin_with(
            true,
            Some("739152"),
            || Ok(Admin),
            || Ok(Some((Admin, promoted.clone()))),
            |_, _| Err(ServiceError::Win32("config write failed".into())),
            |_| panic!("Fail-Closed: must NEVER save new Admin PIN when origin severing fails"),
            || panic!("must not clear"),
            true,
            || true,
            |_| Ok(()),
        );
        assert!(matches!(failed, Response::Error { .. }));

        // 2. On success, save_config(origin=None) MUST happen strictly BEFORE save_pin.
        let order = std::cell::RefCell::new(Vec::new());
        let mut saved_cfg: Option<HostConfig> = None;
        let ok = manager.set_unattended_pin_with(
            true,
            Some("739152"),
            || Ok(Admin),
            || Ok(Some((Admin, promoted))),
            |_, c| {
                order.borrow_mut().push("save_config");
                saved_cfg = Some(c.clone());
                Ok(())
            },
            |_| {
                order.borrow_mut().push("save_pin");
                Ok(())
            },
            || panic!("must not clear"),
            true,
            || true,
            |_| Ok(()),
        );
        assert!(matches!(ok, Response::Ack { ok: true, .. }));
        assert_eq!(*order.borrow(), vec!["save_config", "save_pin"]);
        assert_eq!(saved_cfg.unwrap().pre_login_origin, None);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn console_can_toggle_curtain_on_an_admin_host_without_rewriting_other_settings() {
        let (dir, manager) = temp_manager("curtain-console");
        let caller = Console([3; 32]);
        let mut admin = HostConfig {
            enabled: true,
            pre_login_access_enabled: true,
            pre_login_origin: Some(PreLoginOrigin::Admin),
            pre_login_prev_uac: Some(false),
            options: ServiceHostOptions {
                allow_uac_control: true,
                allow_hevc: true,
                allow_remote_vdd_control: true,
                ..store::default_host_options()
            },
        };
        *manager.config.lock().unwrap() = admin.clone();
        for enabled in [true, false] {
            let mut expected = admin.clone();
            expected.options.allow_host_curtain = enabled;
            let res = manager.set_permission_with(
                HostPermission::Curtain(enabled),
                || Ok(caller),
                || Ok(Some((Admin, admin.clone()))),
                |scope, cfg| {
                    assert!(scope == Admin);
                    assert_eq!(cfg, &expected);
                    manager.store.save_config(cfg)
                },
            );
            assert!(matches!(res, Response::Ack { ok: true, .. }));
            assert_eq!(*manager.config.lock().unwrap(), expected);
            assert_eq!(manager.store.load_config().unwrap(), expected);
            admin = expected;
        }
        for (principal, owner) in [(SettingsScope::Unbound, Admin), (caller, Console([4; 32]))] {
            assert_unauthorized(manager.set_permission_with(
                HostPermission::Curtain(true),
                || Ok(principal),
                || Ok(Some((owner, admin.clone()))),
                |_, _| panic!("must not write without permission"),
            ));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_silent_worker_never_makes_a_settings_request_local() {
        use crate::requests::dispatch_with_manager;
        use tailnet_desk_protocol::ServiceIpcRequest as Request;

        let (dir, manager) = temp_manager("silent-worker");
        let request = || dispatch_with_manager(&Request::GetSecurityLog, Some(&manager));
        assert!(!matches!(request(), Ok(Response::Error { .. }) | Err(_)));

        // Alive, but it never answers: it may be serving a remote session.
        let _client = attach_test_worker(&manager, Duration::from_secs(3));
        manager
            .worker
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .consecutive_failures = 0;
        assert!(matches!(
            request(),
            Ok(Response::Error { ref message, .. }) if message.as_str() == UNAVAILABLE_DENIAL.message
        ));
        assert!(matches!(
            manager.recover_settings_protection(false),
            Err(ServiceError::AccessDenied(_))
        ));
        assert!(manager.worker.lock().unwrap().is_some());
        drop(manager);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_worker_that_is_shutting_down_does_not_count_as_no_session() {
        let (dir, manager) = temp_manager("stopping");
        let _client = attach_test_worker(&manager, Duration::from_secs(3));
        std::thread::scope(|threads| {
            let stopping = threads.spawn(|| manager.stop_worker(crate::HostStop::Disconnect));
            while manager.worker.lock().unwrap().is_some() {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(!stopping.is_finished());
            assert!(manager.active_session_and_pending().is_err());
            stopping.join().unwrap();
        });
        assert!(matches!(
            manager.active_session_and_pending(),
            Ok((None, 0))
        ));
        drop(manager);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unchanged_host_options_are_neither_saved_nor_audited() {
        let (dir, manager) = temp_manager("options-noop");
        let mut options = manager.config.lock().unwrap().options.clone();
        let saves = std::cell::Cell::new(0);
        let set = |options: &ServiceHostOptions| {
            manager.set_host_options_with(
                options.clone(),
                || Ok(SettingsScope::Admin),
                || Ok(Some(SettingsScope::Admin)),
                |_, _| {
                    saves.set(saves.get() + 1);
                    Ok(())
                },
            )
        };
        let _ = set(&options);
        assert_eq!(saves.get(), 0);

        options.allow_uac_control = !options.allow_uac_control;
        let _ = set(&options);
        assert_eq!(saves.get(), 1);
        drop(manager);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn test_remote_session() -> ActiveSessionInfo {
        use tailnet_desk_protocol::{AuthMode, DesktopKind, ServiceHostSession};

        ActiveSessionInfo {
            session: ServiceHostSession {
                session_id: "sess-1".into(),
                peer_id: "peer".into(),
                peer_name: "Peer".into(),
                peer_ip: "100.64.0.9".into(),
                state: "connected".into(),
                view_only: false,
                active_desktop: DesktopKind::Default,
                uac_control_active: false,
                privacy_paused: false,
                pause: None,
                host_curtain_active: false,
                origin_auth_mode: Some(AuthMode::UnattendedPin),
                otp_verified: false,
            },
            network: Some("tailnet-1".into()),
            dns_suffix: Some("office.ts.net".into()),
        }
    }

    #[test]
    fn unchanged_settings_protection_preserves_leases_proof_audit_and_worker_options() {
        use crate::requests::dispatch_with_manager;
        use tailnet_desk_protocol::RequiredFactors;

        let (dir, manager) = temp_manager("protection-noop");
        let store = &manager.store;
        store
            .save_pin(&PinCredential::from_pin("849271").unwrap())
            .unwrap();
        let scope = manager.caller_scope_or_default();
        let active = test_remote_session();
        let mut paused = active.clone();
        paused.session.privacy_paused = true;
        let access = &manager.settings_access;
        let unlock = |session| {
            assert!(access
                .unlock(store, scope, Some(session), Some("849271"), None)
                .is_ok_and(|snapshot| snapshot.lease_active));
        };
        let leased = |session| {
            access
                .access_snapshot(store, scope, Some(session))
                .lease_active
        };
        let proof = || {
            access.has_recent_console_proof(
                store,
                RequiredFactors {
                    pin: true,
                    totp: false,
                },
            )
        };
        let audit_count = || {
            store
                .read_security_log(now_unix())
                .unwrap()
                .iter()
                .filter(|entry| entry.event == "settingsProtectionChanged")
                .count()
        };
        let save = |expected_revision, remote| {
            dispatch_with_manager(
                &Request::SetSettingsProtection {
                    expected_revision,
                    remote,
                    local: LocalSettingsAuth::Off,
                },
                Some(&manager),
            )
        };

        // A paused remote session can retain its lease alongside a local unlock.
        unlock(&active);
        unlock(&paused);
        assert!(proof());
        let initial = store.settings_enforcement().unwrap().policy;
        let before = audit_count();
        let seen = capture_commands_with_session(&manager, Some(&paused), || {
            assert!(matches!(
                save(initial.revision, initial.remote),
                Ok(Response::SettingsProtectionResponse { policy, access })
                    if policy == initial && access.lease_active
            ));
            assert!(matches!(
                save(initial.revision + 1, initial.remote),
                Err(ServiceError::AccessDenied(reason)) if reason.contains("revision conflict")
            ));
        });
        assert!(seen
            .iter()
            .all(|cmd| matches!(cmd, WorkerCommand::GetSnapshot)));
        assert_eq!(audit_count(), before);
        assert_eq!(store.settings_enforcement().unwrap().policy, initial);
        assert!(proof());
        assert!(leased(&paused));
        assert!(leased(&active));

        // Observing an unpaused session above invalidated the local proof by design.
        unlock(&paused);
        assert!(proof());
        let seen = capture_commands_with_session(&manager, Some(&paused), || {
            assert!(matches!(
                save(initial.revision, RemoteSettingsAccess::PausedOrLocalOnly),
                Ok(Response::SettingsProtectionResponse { policy, access })
                    if policy.revision == initial.revision + 1 && !access.lease_active
            ));
        });
        assert_eq!(
            seen.iter()
                .filter(|cmd| matches!(cmd, WorkerCommand::UpdateOptions { .. }))
                .count(),
            1
        );
        assert_eq!(audit_count(), before + 1);
        assert!(!proof());
        assert!(!leased(&active));
        drop(manager);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_silent_worker_keeps_the_remote_unlock_but_can_still_be_locked() {
        use crate::requests::dispatch_with_manager;
        use tailnet_desk_protocol::SettingsGateState;

        let (dir, manager) = temp_manager("silent-lease");
        let pin = tailnet_desk_tailnet::PinCredential::from_pin("849271").unwrap();
        manager.store.save_pin(&pin).unwrap();
        manager.config.lock().unwrap().enabled = true;
        let active = test_remote_session();
        let scope = manager.caller_scope_or_default();
        assert!(manager
            .settings_access
            .unlock(&manager.store, scope, Some(&active), Some("849271"), None)
            .is_ok());
        let unlocked = || {
            manager
                .settings_access
                .access_snapshot(&manager.store, scope, Some(&active))
                .lease_active
        };

        let _client = attach_test_worker(&manager, Duration::from_secs(3));
        manager
            .worker
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .consecutive_failures = 0;
        let Response::HostSnapshot {
            settings_access: Some(access),
            ..
        } = manager.get_host_snapshot()
        else {
            panic!("expected a host snapshot");
        };
        assert_eq!(access.gate, SettingsGateState::Unavailable);
        assert!(manager.worker.lock().unwrap().is_some());
        assert!(unlocked());

        let locked = dispatch_with_manager(&Request::LockSettings, Some(&manager));
        assert!(matches!(
            locked,
            Ok(Response::SettingsAccessResponse { .. })
        ));
        assert!(!unlocked());
        drop(manager);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_recovery_that_leaves_the_pin_behind_is_reported_as_incomplete() {
        use std::os::windows::fs::OpenOptionsExt;

        let (dir, manager) = temp_manager("recovery-pin");
        let pin = tailnet_desk_tailnet::PinCredential::from_pin("849271").unwrap();
        manager.store.save_pin(&pin).unwrap();

        // Readable and writable by others, but not deletable.
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(3)
            .open(dir.join("pin.json"))
            .unwrap();
        let err = manager
            .recover_settings_protection(true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("settings recovery incomplete"), "{err}");
        assert!(err.contains("pin"), "{err}");
        assert!(manager.store.has_pin());

        drop(held);
        manager.recover_settings_protection(true).unwrap();
        assert!(!manager.store.has_pin());
        drop(manager);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_recovery_for_a_damaged_pin_keeps_one_that_works_again() {
        use std::os::windows::fs::OpenOptionsExt;
        const RPC_S_SERVER_UNAVAILABLE: u32 = 1722;
        const DAMAGED: u32 = 0x8009_000B;
        let pin = tailnet_desk_tailnet::PinCredential::from_pin("849271").unwrap();
        let recover = |manager: &HostManager, clear| {
            let answer = manager.recover_settings_protection(clear);
            answer.map(drop).map_err(|err| err.to_string())
        };
        let with_pin = || {
            let (dir, manager) = temp_manager("recovery-damaged-pin");
            manager.store.save_pin(&pin).unwrap();
            let file = dir.join("pin.json");
            let good = std::fs::read(&file).unwrap();
            (dir, manager, file, good)
        };
        // The recovery was offered, because the PIN is damaged.
        let offered = || {
            let (dir, manager, file, good) = with_pin();
            std::fs::write(&file, b"damaged").unwrap();
            for _ in 0..3 {
                assert!(!manager.settings_access.damage_offered_recovery());
                manager.settings_snapshot(SettingsScope::LocalUser);
            }
            assert!(manager.settings_access.damage_offered_recovery());
            (dir, manager, file, good)
        };
        let end = |dir: std::path::PathBuf, manager: HostManager| {
            drop(manager);
            std::fs::remove_dir_all(dir).unwrap();
        };

        // A good PIN that was forgotten.
        let (dir, manager, file, _) = with_pin();
        recover(&manager, true).unwrap();
        assert!(!file.exists());
        end(dir, manager);

        // Damaged all the time: it goes only with the credentials, and then the settings open.
        let (dir, manager, file, _) = offered();
        let answer = recover(&manager, false).unwrap_err();
        assert!(answer.contains("incomplete: pin"), "{answer}");
        assert_eq!(std::fs::read(&file).unwrap(), b"damaged");
        recover(&manager, true).unwrap();
        assert!(!file.exists() && !manager.settings_access.damage_offered_recovery());
        let gate = manager.settings_snapshot(SettingsScope::LocalUser).gate;
        assert_eq!(gate, tailnet_desk_protocol::SettingsGateState::Allowed);
        end(dir, manager);

        // Nobody can tell now whether it is damaged, so nobody says that all is done.
        let (dir, manager, file, good) = with_pin();
        let mut open = std::fs::OpenOptions::new();
        let held = open.read(true).share_mode(0).open(&file).unwrap();
        for clear in [false, true] {
            let answer = recover(&manager, clear).unwrap_err();
            assert!(answer.contains("incomplete: pin"), "{answer}");
        }
        drop(held);
        assert!(std::fs::read(&file).unwrap() == good);
        recover(&manager, false).unwrap();
        assert!(std::fs::read(&file).unwrap() == good);
        end(dir, manager);

        // It works again before the owner has agreed, and the page has already seen that.
        let (dir, manager, file, good) = offered();
        std::fs::write(&file, &good).unwrap();
        manager.settings_snapshot(SettingsScope::LocalUser);
        let mut cfg = manager.store.load_config().unwrap();
        cfg.enabled = true;
        manager.store.save_config(&cfg).unwrap();
        let answer = recover(&manager, true).unwrap_err();
        assert!(answer.contains(RECOVERY_PIN_WORKS_MSG), "{answer}");
        assert!(std::fs::read(&file).unwrap() == good);
        // The rest is done.
        assert!(!manager.store.load_config().unwrap().enabled);
        // It is a PIN like any other now.
        recover(&manager, true).unwrap();
        assert!(!file.exists());
        end(dir, manager);

        // It works again, but not all of the recovery worked. That is said first.
        let (dir, manager, file, good) = offered();
        manager.store.set_remember_policy(true).unwrap();
        std::fs::write(&file, &good).unwrap();
        let mut open = std::fs::OpenOptions::new();
        let open = open.read(true).share_mode(0);
        let held = open.open(dir.join("remembered-host.bin")).unwrap();
        for _ in 0..2 {
            let answer = recover(&manager, true).unwrap_err();
            assert!(answer.contains("incomplete: devices"), "{answer}");
            assert!(!answer.contains(RECOVERY_PIN_WORKS_MSG), "{answer}");
        }
        drop(held);
        let answer = recover(&manager, true).unwrap_err();
        assert!(answer.contains(RECOVERY_PIN_WORKS_MSG), "{answer}");
        assert!(std::fs::read(&file).unwrap() == good);
        end(dir, manager);

        // The offer was about the damaged PIN, and not about the one that was set after it.
        let (dir, manager, file, good) = offered();
        let set = manager.set_unattended_pin(true, Some("135790"));
        assert!(matches!(set, Response::Ack { ok: true, .. }), "{set:?}");
        assert!(std::fs::read(&file).unwrap() != good);
        // Nor were the reads before: this is the first one that finds the new PIN damaged.
        let fresh = std::fs::read(&file).unwrap();
        std::fs::write(&file, b"damaged").unwrap();
        let gate = manager.settings_snapshot(SettingsScope::LocalUser).gate;
        assert_eq!(gate, tailnet_desk_protocol::SettingsGateState::Unavailable);
        std::fs::write(&file, fresh).unwrap();
        recover(&manager, true).unwrap();
        assert!(!file.exists());
        end(dir, manager);

        // The offer is too old to be what this is about.
        let (dir, manager, file, good) = offered();
        std::fs::write(&file, &good).unwrap();
        manager.settings_access.age_recovery_offer();
        recover(&manager, true).unwrap();
        assert!(!file.exists());
        end(dir, manager);

        // Nobody has looked before, and it is damaged only when the recovery begins.
        let (dir, manager, file, good) = with_pin();
        store::refused::decrypting(1, DAMAGED);
        let answer = recover(&manager, true).unwrap_err();
        assert!(store::refused::decrypting_again(1));
        assert!(answer.contains(RECOVERY_PIN_WORKS_MSG), "{answer}");
        assert!(std::fs::read(&file).unwrap() == good);
        end(dir, manager);

        // Windows cannot decrypt anything for a moment, at each point of the recovery.
        let mut kept = 0;
        for skip in 0.. {
            let (dir, manager, file, good) = with_pin();
            store::refused::decrypting_after(skip, 1, RPC_S_SERVER_UNAVAILABLE);
            let answer = recover(&manager, true);
            let reached = store::refused::decrypting_again(1);
            if file.exists() {
                assert!(answer.unwrap_err().contains("incomplete: pin"));
                assert!(std::fs::read(&file).unwrap() == good);
                kept += 1;
            }
            end(dir, manager);
            if !reached {
                break;
            }
        }
        assert_eq!(kept, 1);
    }

    const ALICE: SettingsScope = Console([1; 32]);
    const BOB: SettingsScope = Console([2; 32]);

    /// Made once, because that takes long on purpose.
    fn some_pin() -> PinCredential {
        static PIN: std::sync::OnceLock<PinCredential> = std::sync::OnceLock::new();
        PIN.get_or_init(|| PinCredential::from_pin("739154").unwrap())
            .clone()
    }

    fn done(reply: Response) {
        assert!(matches!(reply, Response::Ack { ok: true, .. }), "{reply:?}");
    }

    fn reset(manager: &HostManager, clear: bool) -> Result<(), String> {
        let answer = Admin.with_request(|| manager.recover_settings_protection(clear));
        answer.map(drop).map_err(|err| err.to_string())
    }

    fn owner_of(manager: &HostManager) -> Option<SettingsScope> {
        let stored = manager.store.scoped_config().unwrap();
        stored.map(|(owner, _)| owner)
    }

    /// The account at the PC presses "remote access". Returns why that is refused.
    fn turn_on(manager: &HostManager, who: SettingsScope) -> Result<(), String> {
        match who.with_request(|| manager.set_host_enabled(true)) {
            Response::Error { message, .. } => Err(message),
            reply => {
                done(reply);
                Ok(())
            }
        }
    }

    /// Alice hosts with a PIN and an authenticator, or an administrator has also turned on
    /// access before sign-in for that.
    fn hosted_by_alice(before_sign_in: bool) -> (PathBuf, HostManager) {
        let (dir, manager) = temp_manager("reset-owner");
        ALICE.with_request(|| {
            let store = &manager.store;
            store.save_pin(&some_pin()).unwrap();
            store
                .import_secret("GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ")
                .unwrap();
            done(manager.set_host_enabled(true));
        });
        if before_sign_in {
            done(Admin.with_request(|| manager.set_pre_login_access(true)));
        }
        let owner = if before_sign_in { Admin } else { ALICE };
        assert!(owner_of(&manager) == Some(owner));
        (dir, manager)
    }

    #[test]
    fn host_snapshot_never_turns_an_unreadable_config_into_user_scope_and_pre_login_off() {
        let _console = store::simulated::Service::start(Some(ALICE));
        let _registry = store::simulated::UacControl::start(Some(1));
        let (dir, manager) = hosted_by_alice(true);
        let file = dir.join("host_config.json");
        let saved = std::fs::read(&file).unwrap();
        let on = || {
            assert!(matches!(
                manager.get_host_snapshot(),
                Response::HostSnapshot {
                    enabled: true,
                    settings_scope: HostSettingsScope::Admin,
                    pre_login_access_enabled: true,
                    ..
                }
            ));
        };
        on();
        let alias = dir.join("linked-config");
        std::fs::hard_link(&file, &alias).unwrap();
        assert!(matches!(
            manager.get_host_snapshot(),
            Response::Error { .. }
        ));
        std::fs::remove_file(alias).unwrap();
        on();
        std::fs::write(&file, b"damaged").unwrap();
        assert!(matches!(
            manager.get_host_snapshot(),
            Response::Error { .. }
        ));
        std::fs::write(&file, saved).unwrap();
        on();
        drop(manager);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn access_before_the_sign_in_is_not_shown_while_hosting_is_off() {
        let _console = store::simulated::Service::start(Some(ALICE));
        let _registry = store::simulated::UacControl::start(Some(1));
        let (dir, manager) = hosted_by_alice(true);
        let shown = || match manager.get_host_snapshot() {
            Response::HostSnapshot {
                enabled,
                pre_login_access_enabled,
                ..
            } => (enabled, pre_login_access_enabled),
            other => panic!("{other:?}"),
        };
        assert_eq!(shown(), (true, true));
        // As after a restart when "off" could not be stored.
        manager.config().enabled = false;
        assert!(manager.store.load_config().unwrap().enabled);
        assert_eq!(shown(), (false, false));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// It is hers again, and nobody else's.
    fn only_alice_can_turn_it_on(manager: &HostManager, console: &store::simulated::Service) {
        assert!(!manager.is_enabled());
        console.switch(Some(BOB));
        let refused = turn_on(manager, BOB).unwrap_err();
        assert_eq!(refused, "host configuration belongs to another account");
        console.switch(Some(ALICE));
        turn_on(manager, ALICE).unwrap();
        assert!(manager.is_enabled());
        assert!(owner_of(manager) == Some(ALICE));
    }

    #[test]
    fn a_reset_leaves_the_pc_to_the_account_that_has_it() {
        for n in 0..24 {
            let (clear, restart, before_sign_in) = (n & 1 != 0, n & 2 != 0, n & 4 != 0);
            // Who is at the PC while an administrator resets it.
            let there = [Some(ALICE), Some(BOB), None][n / 8];
            let console = store::simulated::Service::start(Some(ALICE));
            let (dir, mut manager) = hosted_by_alice(before_sign_in);
            console.switch(there);
            reset(&manager, clear).unwrap();
            if restart {
                manager = HostManager::new(manager.store.clone());
            }
            let (owner, cfg) = manager.store.scoped_config().unwrap().unwrap();
            assert!(owner == ALICE, "{n}");
            assert!(!cfg.enabled && !cfg.pre_login_access_enabled, "{n}");
            assert_eq!(cfg.pre_login_origin, None);
            let pin = manager.store.scoped_pin().unwrap().map(|(owner, _)| owner);
            assert!(pin == (!clear).then_some(ALICE), "{n}");
            // Nobody gets in with what was kept while somebody else is there.
            for other in [Some(BOB), None] {
                console.switch(other);
                assert!(!manager.store.has_pin());
                assert!(!manager.store.unattended_policy().unwrap().1);
            }
            console.switch(Some(ALICE));
            // One is saved anew as in the run in which this was found, the other one removed.
            let new = clear.then_some("849271").filter(|_| n < 8);
            done(ALICE.with_request(|| manager.set_unattended_pin(new.is_some(), new)));
            only_alice_can_turn_it_on(&manager, &console);
            drop(manager);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn a_reset_leaves_the_pc_to_its_administrator() {
        for (case, clear) in (0..4).flat_map(|case| [(case, false), (case, true)]) {
            let _console = store::simulated::Service::start(Some(ALICE));
            let (dir, manager) = match case {
                0..=1 => {
                    let (dir, manager) = temp_manager("reset-admin");
                    Admin.with_request(|| {
                        manager.store.save_pin(&some_pin()).unwrap();
                        done(manager.set_host_enabled(true));
                        if case == 1 {
                            done(manager.set_pre_login_access(true));
                        }
                    });
                    (dir, manager)
                }
                // An administrator took it over, or set the PIN for the sign-in screen.
                _ => {
                    let (dir, manager) = hosted_by_alice(case == 3);
                    Admin.with_request(|| match case {
                        2 => done(manager.set_host_enabled(true)),
                        _ => done(manager.set_unattended_pin(true, Some("135790"))),
                    });
                    (dir, manager)
                }
            };
            reset(&manager, clear).unwrap();
            assert!(owner_of(&manager) == Some(Admin), "{case}");
            let refused = turn_on(&manager, ALICE).unwrap_err();
            assert_eq!(refused, "administrator required for host configuration");
            assert!(!manager.is_enabled());
            turn_on(&manager, Admin).unwrap();
            drop(manager);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn a_reset_without_an_owner_makes_nobody_the_owner() {
        // Nothing stored, and settings of before there were owners.
        let on = HostConfig {
            enabled: true,
            ..Default::default()
        };
        for old in [None, Some(HostConfig::default()), Some(on)] {
            let _console = store::simulated::Service::start(Some(ALICE));
            let (dir, manager) = temp_manager("reset-new");
            let file = dir.join("host_config.json");
            if let Some(old) = &old {
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(&file, serde_json::to_vec(old).unwrap()).unwrap();
            }
            // Its PIN is nobody's either.
            if old.is_some() {
                let pin = serde_json::to_vec(&some_pin()).unwrap();
                std::fs::write(dir.join("pin.json"), pin).unwrap();
            }
            let manager = HostManager::new(manager.store.clone());
            let notice = |manager: &HostManager| {
                let Response::HostSnapshot { recovery, .. } = manager.get_host_snapshot() else {
                    panic!("no snapshot");
                };
                (recovery.enable_host, recovery.reset_pin)
            };
            let was_on = old.as_ref().is_some_and(|old| old.enabled);
            assert_eq!(notice(&manager), (was_on, old.is_some()));
            reset(&manager, true).unwrap();
            assert_eq!(notice(&manager), (false, false));
            assert!(owner_of(&manager).is_none());
            assert_eq!(file.exists(), old.is_some());
            let manager = HostManager::new(manager.store.clone());
            assert_eq!(notice(&manager), (false, false));
            assert!(!manager.is_enabled());
            turn_on(&manager, ALICE).unwrap();
            assert!(owner_of(&manager) == Some(ALICE));
            drop(manager);
            std::fs::remove_dir_all(dir).unwrap();
        }
        // Damaged: it was somebody's, and nobody knows whose.
        let _console = store::simulated::Service::start(Some(ALICE));
        let (dir, manager) = hosted_by_alice(false);
        std::fs::write(dir.join("host_config.json"), b"damaged").unwrap();
        let manager = HostManager::new(manager.store.clone());
        reset(&manager, true).unwrap();
        let refused = turn_on(&manager, ALICE).unwrap_err();
        assert_eq!(refused, "administrator required for host configuration");
        turn_on(&manager, Admin).unwrap();
        drop(manager);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_reset_that_failed_half_way_is_finished_by_the_next_one() {
        use std::os::windows::fs::OpenOptionsExt;
        const RPC_S_SERVER_UNAVAILABLE: u32 = 1722;
        const FILES: [&str; 3] = ["host_config.json", "pin.json", "totp-otc.bin"];
        let mut failed = 0;
        let mut faults = [0; 4];
        // One file cannot be replaced, or Windows cannot decrypt something for a moment.
        let mut n = 0;
        while n < 4 {
            let (clear, before_sign_in) = (n & 1 != 0, n & 2 != 0);
            let fault = faults[n];
            let console = store::simulated::Service::start(Some(ALICE));
            let (dir, manager) = hosted_by_alice(before_sign_in);
            let held = FILES.get(fault).map(|name| {
                let mut open = std::fs::OpenOptions::new();
                open.read(true).share_mode(3).open(dir.join(name)).unwrap()
            });
            if held.is_none() {
                let skip = (fault - FILES.len()) as u32;
                store::refused::decrypting_after(skip, 1, RPC_S_SERVER_UNAVAILABLE);
            }
            let answer = reset(&manager, clear);
            let reached = store::refused::decrypting_again(1);
            drop(held);
            let manager = HostManager::new(manager.store.clone());
            if answer.is_err() {
                failed += 1;
                console.switch(Some(BOB));
                assert!(turn_on(&manager, BOB).is_err(), "{n}");
                console.switch(Some(ALICE));
                reset(&manager, clear).unwrap();
            }
            let pin = manager.store.scoped_pin().unwrap().map(|(owner, _)| owner);
            assert!(pin == (!clear).then_some(ALICE), "{n} {answer:?}");
            assert!(owner_of(&manager) == Some(ALICE), "{n} {answer:?}");
            only_alice_can_turn_it_on(&manager, &console);
            drop(manager);
            std::fs::remove_dir_all(dir).unwrap();
            // Until there is nothing left that could fail.
            if fault < FILES.len() || reached {
                faults[n] += 1;
            } else {
                n += 1;
            }
        }
        assert!(faults.iter().all(|n| *n > FILES.len() + 3), "{faults:?}");
        assert!(failed > 0);
    }

    #[test]
    fn a_reset_goes_on_from_a_half_done_change_of_access_before_sign_in() {
        for clear in [false, true] {
            // It was being turned on, and only the PIN and the key were changed.
            let console = store::simulated::Service::start(Some(ALICE));
            let (dir, manager) = hosted_by_alice(false);
            let pin = manager.store.load_pin().unwrap().unwrap();
            assert!(manager.store.promote_totp_owner(Some(ALICE)).unwrap());
            manager.store.save_pin_in_scope(Admin, &pin).unwrap();
            let manager = HostManager::new(manager.store.clone());
            reset(&manager, clear).unwrap();
            assert!(owner_of(&manager) == Some(ALICE));
            // Nobody can tell that this PIN was not set by the administrator.
            let kept = manager.store.scoped_pin().unwrap().map(|(owner, _)| owner);
            assert!(kept == (!clear).then_some(Admin));
            console.switch(None);
            assert!(!manager.store.unattended_policy().unwrap().1);
            console.switch(Some(ALICE));
            turn_on(&manager, ALICE).unwrap();
            drop(manager);
            std::fs::remove_dir_all(dir).unwrap();

            // It was being turned off, and only the PIN was given back.
            let (dir, manager) = hosted_by_alice(true);
            manager.store.save_pin_in_scope(ALICE, &pin).unwrap();
            let manager = HostManager::new(manager.store.clone());
            reset(&manager, clear).unwrap();
            only_alice_can_turn_it_on(&manager, &console);
            drop(manager);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn a_reset_does_not_give_the_key_of_an_administrator_to_an_account() {
        let console = store::simulated::Service::start(Some(ALICE));
        let (dir, manager) = hosted_by_alice(true);
        Admin.with_request(|| {
            let store = &manager.store;
            store.clear_secret().unwrap();
            store
                .import_secret("GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ")
                .unwrap();
        });
        reset(&manager, false).unwrap();
        assert!(owner_of(&manager) == Some(ALICE));
        console.switch(None);
        assert!(manager.store.unattended_policy().unwrap().1);
        console.switch(Some(ALICE));
        assert!(ALICE.with_request(|| manager.store.clear_secret()).is_err());
        drop(manager);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_reset_gives_the_pc_back_only_when_all_the_rest_is_done() {
        use std::os::windows::fs::OpenOptionsExt;
        for (clear, uac) in [(false, false), (false, true), (true, false), (true, true)] {
            let console = store::simulated::Service::start(Some(ALICE));
            // She had turned UAC control off, and access before sign-in turned it on.
            let registry = store::simulated::UacControl::start(Some(0));
            let (dir, manager) = hosted_by_alice(true);
            store::set_uac_control_policy(true).unwrap();
            manager.store.set_remember_policy(true).unwrap();
            registry.read_only(uac);
            let held = (!uac).then(|| {
                let mut open = std::fs::OpenOptions::new();
                let open = open.read(true).share_mode(0);
                open.open(dir.join("remembered-host.bin")).unwrap()
            });
            let answer = reset(&manager, clear).unwrap_err();
            let step = if uac { "uacPolicy" } else { "devices" };
            assert!(answer.ends_with(&format!("incomplete: {step}")), "{answer}");
            drop(held);
            registry.read_only(false);
            let manager = HostManager::new(manager.store.clone());
            assert!(!manager.is_enabled());
            assert!(owner_of(&manager) == Some(Admin));
            assert_eq!(
                turn_on(&manager, ALICE).unwrap_err(),
                "administrator required for host configuration"
            );
            reset(&manager, clear).unwrap();
            assert_eq!(registry.value(), Some(0));
            only_alice_can_turn_it_on(&manager, &console);
            drop(manager);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn hosting_stays_off_after_a_restart_although_that_could_not_be_stored() {
        use std::os::windows::fs::OpenOptionsExt;
        for (by_reset, before_sign_in) in [(false, false), (true, false), (true, true)] {
            let console = store::simulated::Service::start(Some(ALICE));
            let (dir, manager) = hosted_by_alice(before_sign_in);
            manager.store.set_remember_policy(true).unwrap();
            let owner = owner_of(&manager).unwrap();
            let mut open = std::fs::OpenOptions::new();
            let open = open.read(true).share_mode(3);
            let held = open.open(dir.join("host_config.json")).unwrap();
            let off =
                |manager: &HostManager| owner.with_request(|| manager.set_host_enabled(false));
            if by_reset {
                let answer = reset(&manager, false).unwrap_err();
                assert!(answer.contains("hostConfig,policy"), "{answer}");
            } else {
                let answer = off(&manager);
                assert!(matches!(answer, Response::Error { .. }), "{answer:?}");
            }
            // The service ends here.
            drop(held);
            assert!(manager.store.load_config().unwrap().enabled);
            let manager = HostManager::new(manager.store.clone());
            assert!(!manager.is_enabled(), "{by_reset}");
            assert!(manager.store.device_access(now_unix()).is_err());
            // The next try stores it, and then the devices are free again.
            if by_reset {
                reset(&manager, false).unwrap();
            } else {
                done(off(&manager));
            }
            assert!(!manager.store.load_config().unwrap().enabled);
            assert!(!manager.store.device_reset_pending().unwrap());
            assert!(manager.store.device_access(now_unix()).is_ok());
            only_alice_can_turn_it_on(&manager, &console);
            drop(manager);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn a_change_of_the_sign_in_does_not_turn_hosting_on_again_after_a_restart() {
        use std::os::windows::fs::OpenOptionsExt;
        use tailnet_desk_protocol::UnattendedAuthMode::PinOnly;

        type Change = fn(&HostManager) -> Response;
        // Turning the remembering on is refused as long as there is a mark.
        let changes: [(&str, Change); 4] = [
            ("pin", |m| m.set_unattended_pin(true, Some("739152"))),
            ("sign-in", |m| {
                m.store
                    .change_sign_in(|store| store.set_unattended_auth_mode(PinOnly))
                    .unwrap();
                m.set_unattended_auth_mode(PinOnly).unwrap()
            }),
            ("key", |m| m.disable_totp().unwrap()),
            ("forget", |m| m.set_remember_policy(false)),
        ];
        for (tag, change) in changes {
            let _console = store::simulated::Service::start(Some(ALICE));
            let (dir, manager) = hosted_by_alice(false);
            manager.store.set_remember_policy(true).unwrap();
            let mut open = std::fs::OpenOptions::new();
            let open = open.read(true).share_mode(3);
            // The settings cannot be written, neither for "off" nor for what comes after it.
            let held = open.open(dir.join("host_config.json")).unwrap();
            let off = ALICE.with_request(|| manager.set_host_enabled(false));
            assert!(matches!(off, Response::Error { .. }), "{tag}: {off:?}");
            let answer = ALICE.with_request(|| change(&manager));
            assert!(
                !matches!(answer, Response::Error { .. }),
                "{tag}: {answer:?}"
            );
            // The service ends here.
            drop(held);
            assert!(manager.store.load_config().unwrap().enabled, "{tag}");
            let manager = HostManager::new(manager.store.clone());
            assert!(!manager.is_enabled(), "{tag}");

            // Whoever turns hosting on gets it, and only then.
            let held = open.open(dir.join("host_config.json")).unwrap();
            assert!(turn_on(&manager, ALICE).is_err(), "{tag}");
            drop(held);
            assert!(
                !HostManager::new(manager.store.clone()).is_enabled(),
                "{tag}"
            );
            turn_on(&manager, ALICE).unwrap();
            assert!(!manager.store.device_reset_pending().unwrap(), "{tag}");
            assert!(
                HostManager::new(manager.store.clone()).is_enabled(),
                "{tag}"
            );
            drop(manager);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn off_is_stored_once_the_settings_can_be_read_again() {
        const RPC_S_SERVER_UNAVAILABLE: u32 = 1722;
        let _console = store::simulated::Service::start(Some(ALICE));
        let (dir, manager) = hosted_by_alice(false);
        manager.config_unread.store(true, Ordering::Release);
        store::refused::decrypting(100, RPC_S_SERVER_UNAVAILABLE);
        let answer = ALICE.with_request(|| manager.set_host_enabled(false));
        assert!(matches!(answer, Response::Error { .. }), "{answer:?}");
        assert!(store::refused::decrypting_again(100));
        assert!(!manager.is_enabled());
        // Not only hidden by the mark.
        assert!(!manager.store.load_config().unwrap().enabled);
        assert!(owner_of(&manager) == Some(ALICE));
        drop(manager);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn off_is_retried_if_the_recovered_settings_cannot_be_replaced() {
        use std::os::windows::fs::OpenOptionsExt;
        const RPC_S_SERVER_UNAVAILABLE: u32 = 1722;
        let _console = store::simulated::Service::start(Some(ALICE));
        let _registry = store::simulated::UacControl::start(Some(1));
        for restart in [false, true] {
            let (dir, manager) = hosted_by_alice(false);
            manager.config_unread.store(true, Ordering::Release);
            store::refused::decrypting(100, RPC_S_SERVER_UNAVAILABLE);
            let reply = ALICE.with_request(|| manager.set_host_enabled(false));
            assert!(store::refused::decrypting_again(100));
            assert!(matches!(reply, Response::Error { .. }));

            // The settings are readable again, but Windows still denies replacement.
            let held = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(3)
                .open(dir.join("host_config.json"))
                .unwrap();
            assert!(matches!(
                manager.get_host_snapshot(),
                Response::HostSnapshot { enabled: false, .. }
            ));
            let mut saved = manager.store.load_config().unwrap();
            assert!(saved.enabled);
            drop(held);

            if restart {
                // The pre-login request reads its state, but the outstanding write
                // still fails. Its later activation must not be undone by a retry.
                store::refused::decrypting_after(1, 1, RPC_S_SERVER_UNAVAILABLE);
                let reply = Admin.with_request(|| manager.set_pre_login_access(true));
                assert!(store::refused::decrypting_again(1));
                assert_ok(reply);
                assert!(manager.is_enabled());
                assert!(manager.store.load_config().unwrap().enabled);
                assert!(owner_of(&manager) == Some(Admin));
            } else {
                saved.options.auto_lock_on_disconnect = !saved.options.auto_lock_on_disconnect;
                manager.store.save_config_in_scope(ALICE, &saved).unwrap();
                assert!(!manager.is_enabled());
                saved.enabled = false;
                assert_eq!(manager.store.load_config().unwrap(), saved);
                assert!(owner_of(&manager) == Some(ALICE));
            }
            drop(manager);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn a_retry_still_gives_the_pc_back_after_settings_that_could_not_be_read_now() {
        const RPC_S_SERVER_UNAVAILABLE: u32 = 1722;
        let mut again = 0;
        for skip in 0.. {
            let console = store::simulated::Service::start(Some(ALICE));
            let (dir, manager) = hosted_by_alice(true);
            store::refused::decrypting_after(skip, 1, RPC_S_SERVER_UNAVAILABLE);
            let answer = reset(&manager, false);
            let reached = store::refused::decrypting_again(1);
            // The same service goes on, with what it has in memory.
            if answer.is_err() {
                again += 1;
                reset(&manager, false).unwrap();
            }
            only_alice_can_turn_it_on(&manager, &console);
            drop(manager);
            std::fs::remove_dir_all(dir).unwrap();
            if !reached {
                break;
            }
        }
        assert!(again > 0);
    }

    #[test]
    fn hosting_that_waited_for_its_permission_during_a_reset_stays_off() {
        for before_sign_in in [false, true] {
            let _console = store::simulated::Service::start(Some(ALICE));
            let (dir, manager) = hosted_by_alice(false);
            done(ALICE.with_request(|| manager.set_host_enabled(false)));
            let (who, request) = if before_sign_in {
                let (enabled, state) = (true, None);
                (Admin, Request::SetPreLoginAccess { enabled, state })
            } else {
                let on = Request::SetHostEnabled {
                    enabled: true,
                    initial_options: None,
                    state: None,
                };
                (ALICE, on)
            };
            let mut answer = None;
            // The check asks the worker for its session, and the reset ends before that answers.
            let reset = |command: &WorkerCommand| {
                if matches!(command, WorkerCommand::GetSnapshot) {
                    manager.resets.fetch_add(1, Ordering::AcqRel);
                    return snapshot(None);
                }
                snapshot_or_ack(command, None)
            };
            let commands = capture_commands_from(&manager, reset, || {
                answer = Some(who.with_request(|| manager.answer(&request)));
            });
            assert!(commands.contains(&WorkerCommand::GetSnapshot));
            let answer = answer.unwrap();
            assert!(
                matches!(answer, Response::Ack { ok: false, .. }),
                "{answer:?}"
            );
            assert!(!manager.is_enabled() && !manager.store.load_config().unwrap().enabled);
            assert!(owner_of(&manager) == Some(ALICE));
            drop(manager);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn a_reset_gives_another_state_although_it_shows_the_same() {
        let _console = store::simulated::Service::start(Some(ALICE));
        let (dir, manager) = hosted_by_alice(false);
        done(ALICE.with_request(|| manager.set_host_enabled(false)));
        let shown = || Admin.with_request(|| on_show(&manager));
        let (options, before) = shown();
        assert_eq!(shown().1.shown, before.shown);
        reset(&manager, false).unwrap();
        assert_eq!(shown().0, options);
        // As from the helper for access before sign-in, which looked before the reset.
        let late = Request::SetPreLoginAccess {
            enabled: true,
            state: before.shown,
        };
        assert_state_changed(Admin.with_request(|| manager.answer(&late)));
        assert!(!manager.is_enabled());
        // What is on show now works, also after a restart.
        let manager = HostManager::new(manager.store.clone());
        let now = ALICE.with_request(|| on_show(&manager).1);
        done(ALICE.with_request(|| manager.set_host_enabled_with_options(now, None)));
        drop(manager);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_reset_that_retires_the_devices_owes_nothing_any_more() {
        use std::os::windows::fs::OpenOptionsExt;
        let _console = store::simulated::Service::start(Some(ALICE));
        let (dir, manager) = hosted_by_alice(false);
        manager.store.set_remember_policy(true).unwrap();
        // "Off" cannot be stored at first. Then neither the mark can be written nor the list
        // of the devices, because nobody can tell whether there is a mark.
        let mark = dir.join("remembered-host.revoked");
        std::fs::write(&mark, b"1").unwrap();
        let held = [mark, dir.join("host_config.json")].map(|file| {
            let mut open = std::fs::OpenOptions::new();
            open.read(true).share_mode(3).open(file).unwrap()
        });
        store::refused::looking_after(Some(0));
        // All is free again when the reset stores the settings once more.
        store::refused::after(2 * store::BUSY_TRIES - 1, move || drop(held));
        let answer = reset(&manager, false);
        assert!(!store::refused::looking_after(None));
        assert!(!store::refused::is_waiting());
        answer.unwrap();
        assert!(!manager.transition.lock().unwrap().pending_reset);
        drop(manager);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn hosting_that_was_asked_for_before_a_reset_stays_off() {
        for (clear, shown) in [(false, false), (false, true), (true, false), (true, true)] {
            let _console = store::simulated::Service::start(Some(ALICE));
            let (dir, manager) = hosted_by_alice(false);
            // Off already, so the reset changes nothing that is on show.
            done(ALICE.with_request(|| manager.set_host_enabled(false)));
            let press = |who: SettingsScope| {
                let on = who.with_request(|| on_show(&manager).1);
                if shown {
                    on
                } else {
                    Switch::from(true)
                }
            };
            let ended = |reply| {
                match reply {
                    // It was refused by what it had seen, or because it was too old.
                    Response::Error { .. } if shown => assert_state_changed(reply),
                    Response::Ack { ok: false, .. } => {}
                    _ => panic!("not refused: {reply:?}"),
                }
                assert!(!manager.is_enabled());
                assert!(!manager.store.load_config().unwrap().enabled);
            };
            // The first one comes to nothing, and `asked` is what it took with it.
            reset(&manager, false).unwrap();
            let asked = Asked {
                shown: press(ALICE).shown,
                ..manager.asked(true.into())
            };
            reset(&manager, false).unwrap();
            // It waited for the reset.
            let owner = || Ok(preserved_options_scope(manager.store.scoped_config()?));
            let active = SettingsScope::active_console;
            let scope = || HostManager::activation_scope(&manager.store, owner, active);
            let save = |next: &HostConfig| manager.store.save_config(next);
            ended(
                ALICE.with_request(|| manager.activate_with(asked, None, || Ok(None), scope, save)),
            );
            // Tailscale is asked meanwhile.
            ended(ALICE.with_request(|| {
                manager.set_enabled_with(press(ALICE), None, || {
                    reset(&manager, clear).unwrap();
                    Ok(None)
                })
            }));
            ALICE.with_request(|| manager.store.save_pin(&some_pin()).unwrap());
            ended(Admin.with_request(|| {
                manager.set_pre_login_access_with(
                    press(Admin),
                    || manager.store.write_scope(),
                    || manager.store.scoped_config(),
                    || manager.store.scoped_pin(),
                    SettingsScope::active_console,
                    |scope, pin| manager.store.save_pin_in_scope(scope, pin),
                    |scope, cfg| manager.store.save_config_in_scope(scope, cfg),
                    false,
                    || true,
                    |_| panic!("must not touch the policy"),
                    || {
                        reset(&manager, false).unwrap();
                        Ok(None)
                    },
                )
            }));
            // The next press counts.
            turn_on(&manager, ALICE).unwrap();
            drop(manager);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn a_recovery_that_replaces_a_damaged_host_config_is_complete() {
        let (dir, manager) = temp_manager("recovery-damaged-config");
        std::fs::write(dir.join("host_config.json"), b"damaged").unwrap();
        manager.recover_settings_protection(false).unwrap();
        assert!(!manager.store.load_config().unwrap().enabled);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_recovery_never_replaces_settings_that_it_could_not_read_now() {
        const RPC_S_SERVER_UNAVAILABLE: u32 = 1722;
        let options = ServiceHostOptions {
            auto_lock_on_disconnect: true,
            allow_hevc: false,
            ..store::default_host_options()
        };
        let stored = HostConfig {
            enabled: true,
            options: options.clone(),
            ..Default::default()
        };
        assert_ne!(options, HostConfig::default().options);
        let _console = store::simulated::Service::start(Some(Console([1; 32])));
        let mut kept = 0;
        // Whether they were read at the start, and which reads fail.
        for (unread, skip, times) in [false, true]
            .into_iter()
            .flat_map(|unread| (0..8).flat_map(move |n| [(unread, n, 1), (unread, 0, n + 1)]))
        {
            for clear in [false, true] {
                let what = format!("{unread} {skip} {times} {clear}");
                let (dir, manager) = temp_manager("recovery-busy-config");
                let save = || manager.store.save_config(&stored);
                Admin.with_request(save).unwrap();
                if unread {
                    manager.config_unread.store(true, Ordering::Release);
                } else {
                    *manager.config.lock().unwrap() = stored.clone();
                }
                let read = || std::fs::read(dir.join("host_config.json")).unwrap();
                let before = read();
                store::refused::decrypting_after(skip, times, RPC_S_SERVER_UNAVAILABLE);
                let recover = || manager.recover_settings_protection(clear);
                let answer = Admin.with_request(recover);
                store::refused::decrypting_again(times);
                let now = manager.store.load_config().unwrap();
                assert!(now.options == options, "{what}: {answer:?}");
                if read() == before {
                    let err = answer.unwrap_err().to_string();
                    assert!(err.contains("hostConfig"), "{what}: {err}");
                    kept += 1;
                } else {
                    assert!(!now.enabled, "{what}");
                }
                // The next one works.
                Admin.with_request(recover).unwrap();
                let now = manager.store.load_config().unwrap();
                assert!(!now.enabled && now.options == options, "{what}");
                assert!(!manager.is_enabled(), "{what}");
                drop(manager);
                std::fs::remove_dir_all(dir).unwrap();
            }
        }
        assert!(kept > 0);

        // "Off" cannot be stored at first, and what is in memory is older.
        let (dir, manager) = temp_manager("recovery-older-config");
        Admin.with_request(|| {
            manager.store.save_config(&stored).unwrap();
            store::refused::decrypting(1, RPC_S_SERVER_UNAVAILABLE);
            manager.recover_settings_protection(false).unwrap();
            assert!(store::refused::decrypting_again(1));
        });
        let now = manager.store.load_config().unwrap();
        assert!(!now.enabled && now.options == options, "{now:?}");
        assert!(manager.config().options == options);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn devices_lost_in_a_failed_pin_change_are_reported() {
        use std::os::windows::fs::OpenOptionsExt;

        let (dir, manager) = temp_manager("devices-lost");
        manager.store.set_remember_policy(true).unwrap();
        let notice = || {
            let Response::HostSnapshot { recovery, .. } = manager.get_host_snapshot() else {
                panic!("expected a snapshot");
            };
            recovery.reauthorize_devices
        };
        let change = |hold: bool| {
            let mut held = None;
            let reply = manager.set_unattended_pin_with(
                true,
                Some("849271"),
                || manager.store.write_scope(),
                || manager.store.scoped_config(),
                |_, _| Ok(()),
                |_| {
                    // Nothing can be written from here on, as on a full disk.
                    held = hold.then(|| {
                        std::fs::OpenOptions::new()
                            .read(true)
                            .share_mode(3)
                            .open(dir.join("remembered-host.bin"))
                            .unwrap()
                    });
                    Err(ServiceError::Win32("disk full".into()))
                },
                || Ok(()),
                false,
                || false,
                |_| Ok(()),
            );
            let Response::Error { message, .. } = reply else {
                panic!("expected a failed change");
            };
            message
        };
        assert_eq!(change(false), "failed to persist PIN configuration");
        assert!(!notice());
        let message = change(true);
        assert!(message.contains("failed to persist PIN configuration"));
        assert!(message.contains("sign in again"), "{message}");
        assert!(notice());
        manager.store.set_remember_policy(false).unwrap();
        assert!(!notice());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn turning_remembering_off_ends_the_sessions_it_let_in() {
        let (dir, manager) = temp_manager("remember-off");
        let seen = capture_commands(&manager, || {
            for enabled in [true, false] {
                assert!(matches!(
                    manager.set_remember_policy(enabled),
                    Response::Ack { ok: true, .. }
                ));
            }
        });
        assert_eq!(seen, [WorkerCommand::RevokeAllDeviceLeases]);
        let reply = with_refusing_worker(&manager, || manager.set_remember_policy(false));
        assert!(matches!(reply, Response::Error { .. }));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_recovery_that_cannot_store_hosting_off_keeps_the_protection() {
        use std::os::windows::fs::OpenOptionsExt;

        let (dir, manager) = temp_manager("recovery-config");
        let pin = tailnet_desk_tailnet::PinCredential::from_pin("849271").unwrap();
        manager.store.save_pin(&pin).unwrap();
        {
            let mut cfg = manager.config.lock().unwrap();
            cfg.enabled = true;
            cfg.pre_login_access_enabled = true;
            cfg.pre_login_prev_uac = Some(false);
            cfg.options.allow_uac_control = true;
            manager.store.save_config(&cfg).unwrap();
        }

        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(3)
            .open(dir.join("host_config.json"))
            .unwrap();
        let err = manager
            .recover_settings_protection(true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("settings recovery incomplete"), "{err}");
        assert!(err.contains("hostConfig,policy"), "{err}");
        assert!(manager.store.has_pin());
        assert_eq!(
            manager.config.lock().unwrap().pre_login_prev_uac,
            Some(false)
        );

        drop(held);
        manager.recover_settings_protection(true).unwrap();
        assert!(!manager.store.has_pin());
        let cfg = manager.config.lock().unwrap().clone();
        assert!(!cfg.enabled && !cfg.pre_login_access_enabled);
        assert!(!cfg.options.allow_uac_control);
        assert_eq!(cfg.pre_login_prev_uac, None);
        drop(manager);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn checked_host_options_can_store_a_pending_stop_but_not_overwrite_other_changes() {
        use std::os::windows::fs::OpenOptionsExt;

        let _console = store::simulated::Service::start(Some(ALICE));
        let _registry = store::simulated::UacControl::start(Some(1));
        for restart in [false, true] {
            let (dir, mut manager) = hosted_by_alice(true);
            let held = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(3)
                .open(dir.join("host_config.json"))
                .unwrap();
            let off = Admin.with_request(|| manager.set_host_enabled(false));
            assert!(matches!(off, Response::Error { .. }), "{off:?}");
            drop(held);
            if restart {
                manager = HostManager::new(manager.store.clone());
            }
            let mut saved = manager.store.load_config().unwrap();
            assert!(saved.enabled && !manager.is_enabled());
            let (was, switch) = ALICE.with_request(|| on_show(&manager));
            let request = Request::SetHostOptions {
                options: ServiceHostOptions {
                    share_clipboard_to_viewer: !was.share_clipboard_to_viewer,
                    ..was.clone()
                },
                was: Some(was),
                state: switch.shown,
            };
            let apply = || ALICE.with_request(|| manager.answer(&request));

            let mut newer = saved.clone();
            newer.options.allow_remote_vdd_control = !newer.options.allow_remote_vdd_control;
            manager.store.save_config_in_scope(Admin, &newer).unwrap();
            assert_state_changed(apply());
            assert_eq!(manager.store.load_config().unwrap(), newer);

            // With only the unpersisted stop different, the same press is valid.
            manager.store.save_config_in_scope(Admin, &saved).unwrap();
            done(apply());
            saved.enabled = false;
            saved.options.share_clipboard_to_viewer = !saved.options.share_clipboard_to_viewer;
            assert!(owner_of(&manager) == Some(Admin));
            assert_eq!(manager.store.load_config().unwrap(), saved);
            assert_eq!(*manager.config(), saved);
            assert!(!HostManager::new(manager.store.clone()).is_enabled());
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn hosting_that_could_not_be_stored_as_off_stays_off_when_another_setting_changes() {
        use std::os::windows::fs::OpenOptionsExt;

        type Change = fn(&HostManager) -> Response;
        fn clipboard(on: bool) -> ServiceHostOptions {
            ServiceHostOptions {
                share_clipboard_to_viewer: on,
                ..store::default_host_options()
            }
        }
        let changes: [(&str, Change); 5] = [
            ("permission", |m| m.set_allow_hevc(true)),
            // The clipboard goes with all options, as a newer and as an older app sends them.
            ("clipboard", |m| {
                m.set_host_options(OptionsChange {
                    options: clipboard(false),
                    was: Some(clipboard(true)),
                    state: None,
                })
            }),
            ("clipboard-old-app", |m| {
                m.set_host_options(clipboard(false))
            }),
            ("pin", |m| m.set_unattended_pin(false, None)),
            ("prelogin", |m| m.set_pre_login_access(false)),
        ];
        for (tag, change) in changes {
            let (dir, manager) = temp_manager(&format!("stays-off-{tag}"));
            let pin = PinCredential::from_pin("849271").unwrap();
            manager.store.save_pin(&pin).unwrap();
            let stored = HostConfig {
                enabled: true,
                pre_login_access_enabled: true,
                pre_login_origin: Some(PreLoginOrigin::Admin),
                pre_login_prev_uac: Some(true),
                options: ServiceHostOptions {
                    share_clipboard_to_viewer: true,
                    ..store::default_host_options()
                },
            };
            manager.store.save_config(&stored).unwrap();
            *manager.config.lock().unwrap() = stored;

            let held = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(3)
                .open(dir.join("host_config.json"))
                .unwrap();
            assert!(matches!(
                manager.set_host_enabled(false),
                Response::Error { .. }
            ));
            assert!(!manager.is_enabled());
            drop(held);

            let reply = change(&manager);
            assert!(matches!(reply, Response::Ack { ok: true, .. }), "{tag}");
            assert!(!manager.is_enabled(), "{tag}");
            let saved = manager.store.load_config().unwrap();
            assert!(!saved.enabled, "{tag}");
            assert_eq!(
                saved.options.share_clipboard_to_viewer,
                !tag.starts_with("clipboard")
            );
            drop(manager);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn recovery_does_not_turn_on_uac_control_that_is_off() {
        let (dir, manager) = temp_manager("recovery-uac-off");
        let mut stored = HostConfig {
            enabled: true,
            pre_login_access_enabled: true,
            pre_login_prev_uac: Some(true),
            ..Default::default()
        };
        // Turned off outside the options, so the saved value was not updated.
        stored.options.allow_uac_control = false;
        manager.store.save_config(&stored).unwrap();
        *manager.config.lock().unwrap() = stored;

        manager.recover_settings_protection(false).unwrap();
        assert!(!manager.allow_uac_control());
        assert_eq!(manager.config.lock().unwrap().pre_login_prev_uac, None);
        drop(manager);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pre_login_access_first_finishes_a_pending_device_reset() {
        let (dir, manager) = temp_manager("prelogin-reset");
        let pin = PinCredential::from_pin("849271").unwrap();
        manager.store.save_pin(&pin).unwrap();
        manager.store.set_remember_policy(true).unwrap();
        let held = manager.store.invalidate_lock_for_test();
        manager.store.retire_after_stop().unwrap();

        // The reset cannot finish yet, so nothing may be reported as on.
        assert!(matches!(
            manager.set_pre_login_access(true),
            Response::Error { .. }
        ));
        assert!(!manager.is_enabled());
        assert!(!manager.store.load_config().unwrap().enabled);
        drop(held);

        assert!(matches!(
            manager.set_pre_login_access(true),
            Response::Ack { ok: true, .. }
        ));
        assert!(!manager.store.device_reset_pending().unwrap());
        assert!(manager.store.device_access(now_unix()).is_ok());
        assert!(HostManager::new(manager.store.clone()).is_enabled());
        drop(manager);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn uac_control_turned_back_on_survives_the_end_of_pre_login_access() {
        for by_activation in [false, true] {
            let (dir, manager) = temp_manager("uac-back-on");
            let mut stored = HostConfig {
                enabled: true,
                pre_login_access_enabled: true,
                pre_login_origin: Some(PreLoginOrigin::Admin),
                pre_login_prev_uac: Some(false),
                options: store::default_host_options(),
            };
            stored.options.allow_uac_control = true;
            manager.store.save_config(&stored).unwrap();
            *manager.config.lock().unwrap() = stored.clone();
            let previous = || manager.store.load_config().unwrap().pre_login_prev_uac;
            let ok = |reply| assert!(matches!(reply, Response::Ack { ok: true, .. }));

            // Another option says nothing about UAC control.
            let mut options = stored.options;
            options.allow_host_curtain = !options.allow_host_curtain;
            ok(manager.set_host_options(options.clone()));
            assert_eq!(previous(), Some(false));

            options.allow_uac_control = false;
            ok(manager.set_host_options(options.clone()));
            options.allow_uac_control = true;
            if by_activation {
                ok(manager.set_host_enabled(false));
                ok(manager.set_host_enabled_with_options(true, Some(&options)));
            } else {
                ok(manager.set_host_options(options));
            }
            assert_eq!(previous(), Some(true));
            ok(manager.set_pre_login_access(false));
            assert!(manager.allow_uac_control());
            drop(manager);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_failed_uac_restore_is_kept_for_the_next_recovery() {
        let mut cfg = HostConfig {
            pre_login_prev_uac: Some(false),
            ..Default::default()
        };
        cfg.options.allow_uac_control = true;
        assert!(!restore_uac_before_pre_login(&mut cfg, true, |_| false));
        assert_eq!(cfg.pre_login_prev_uac, Some(false));

        assert!(restore_uac_before_pre_login(&mut cfg, true, |allow| !allow));
        assert_eq!(cfg.pre_login_prev_uac, None);
        assert!(!cfg.options.allow_uac_control);
        assert!(restore_uac_before_pre_login(&mut cfg, true, |_| false));
    }

    #[test]
    fn explicit_hevc_enable_resets_the_marker_with_or_without_a_live_worker() {
        use crate::{host_worker::WorkerState, requests::dispatch_with_manager};
        use tailnet_desk_protocol::ServiceIpcRequest as Request;

        for live in [false, true] {
            let (dir, manager) = temp_manager("hevc-retry");
            let worker = WorkerState::new(manager.store.clone());
            let breaker = worker.breaker();
            let trip = || {
                for _ in 0..2 {
                    breaker.record_failure("hevc", 1, "simulated failure");
                }
                assert!(breaker.status().tripped);
            };
            trip();
            let wait = Duration::from_secs(3);
            let client = live.then(|| attach_test_worker(&manager, wait));
            std::thread::scope(|scope| {
                if let Some(pipe) = &client {
                    scope.spawn(|| {
                        let receive = || -> Envelope<WorkerCommand> {
                            recv_worker_message(pipe, &manager.stop_flag, Some(wait)).unwrap()
                        };
                        let answer = |request: Envelope<WorkerCommand>| {
                            let (body, shutdown) = worker.handle_command(request.body);
                            assert!(!shutdown);
                            send_worker_message(
                                pipe,
                                &manager.stop_flag,
                                &Envelope {
                                    seq: request.seq,
                                    body,
                                },
                                wait,
                            )
                            .unwrap();
                        };
                        for retry in [false, false, true, true, false] {
                            // The settings gate first asks who is connected.
                            let mut request = receive();
                            while matches!(request.body, WorkerCommand::GetSnapshot) {
                                answer(request);
                                request = receive();
                            }
                            let WorkerCommand::UpdateOptions { retry_hevc, .. } = request.body
                            else {
                                panic!("expected an options update");
                            };
                            assert_eq!(retry_hevc, retry);
                            answer(request);
                        }
                    });
                }
                let apply = |request| {
                    let reply = dispatch_with_manager(&request, Some(&manager)).unwrap();
                    assert!(matches!(reply, Response::Ack { ok: true, .. }));
                };
                apply(Request::SetAllowHostCurtain { enabled: true });
                apply(Request::SetAllowHevc { enabled: false });
                assert!(breaker.status().tripped);
                if live {
                    assert!(worker.options().allow_host_curtain);
                    assert!(!worker.allows_hevc());
                }
                apply(Request::SetAllowHevc { enabled: true });
                if live {
                    assert!(worker.allows_hevc());
                    assert_eq!(breaker.status().consecutive_failures, 0);
                    trip();
                }
                // Explicitly enabling an already-enabled option also retries.
                apply(Request::SetAllowHevc { enabled: true });
                apply(Request::SetAllowHostCurtain { enabled: false });
                if live {
                    assert_eq!(breaker.status().consecutive_failures, 0);
                    assert!(worker.allows_hevc());
                    assert!(!worker.options().allow_host_curtain);
                }
            });
            let reopened = WorkerState::new(manager.store.clone());
            assert!(reopened.allows_hevc());
            assert!(!reopened.options().allow_host_curtain);
            assert!(reopened.breaker().allow_hevc());
            assert_eq!(reopened.breaker().status().consecutive_failures, 0);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn hevc_enable_resets_the_marker_even_if_the_worker_does_not_confirm() {
        use crate::host_worker::WorkerState;

        let (dir, manager) = temp_manager("hevc-unconfirmed");
        let breaker = WorkerState::new(manager.store.clone()).breaker();
        for _ in 0..2 {
            breaker.record_failure("hevc", 1, "simulated failure");
        }
        assert!(breaker.status().tripped);
        let wait = Duration::from_secs(3);
        let client = attach_test_worker(&manager, wait);
        let stop = &manager.stop_flag;
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let request: Envelope<WorkerCommand> =
                    recv_worker_message(&client, stop, Some(wait)).unwrap();
                let body = WorkerReply::Ack {
                    ok: false,
                    detail: String::new(),
                };
                let reply = Envelope {
                    seq: request.seq,
                    body,
                };
                send_worker_message(&client, stop, &reply, wait).unwrap();
            });
            assert!(matches!(
                manager.set_allow_hevc(true),
                Response::Error { .. }
            ));
        });
        let restarted = WorkerState::new(manager.store.clone());
        assert!(restarted.allows_hevc());
        assert_eq!(restarted.breaker().status().consecutive_failures, 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn non_admin_console_user_can_toggle_allow_hevc_on_admin_host_without_mutating_scope_or_security_options(
    ) {
        let (dir, manager) = temp_manager("hevc-non-admin-toggle");
        let mut opts = store::default_host_options();
        assert!(!opts.allow_hevc, "allow_hevc default must remain false");
        opts.allow_uac_control = true;
        opts.allow_host_curtain = true;
        let admin_cfg = HostConfig {
            enabled: true,
            pre_login_access_enabled: true,
            pre_login_origin: Some(PreLoginOrigin::Admin),
            pre_login_prev_uac: Some(false),
            options: opts.clone(),
        };
        *manager.config.lock().unwrap() = admin_cfg.clone();
        let console_caller = Console([3; 32]);

        // 1. Toggle ON as non-admin active console user -> succeeds, preserves Admin scope & all other fields.
        let mut saved: Option<(SettingsScope, HostConfig)> = None;
        let res_on = manager.set_permission_with(
            HostPermission::Hevc(true),
            || Ok(console_caller),
            || Ok(Some((Admin, admin_cfg.clone()))),
            |scope, cfg| {
                saved = Some((scope, cfg.clone()));
                Ok(())
            },
        );
        assert!(matches!(res_on, Response::Ack { ok: true, .. }));
        let (scope_on, cfg_on) = saved.take().unwrap();
        assert!(scope_on == Admin);
        assert!(cfg_on.options.allow_hevc);
        assert!(cfg_on.enabled);
        assert!(cfg_on.pre_login_access_enabled);
        assert_eq!(cfg_on.pre_login_origin, admin_cfg.pre_login_origin);
        assert_eq!(cfg_on.pre_login_prev_uac, admin_cfg.pre_login_prev_uac);
        assert!(cfg_on.options.allow_uac_control);
        assert!(cfg_on.options.allow_host_curtain);

        // 2. Toggle OFF as non-admin active console user -> succeeds, preserves Admin scope.
        let res_off = manager.set_permission_with(
            HostPermission::Hevc(false),
            || Ok(console_caller),
            || Ok(Some((Admin, cfg_on.clone()))),
            |scope, cfg| {
                saved = Some((scope, cfg.clone()));
                Ok(())
            },
        );
        assert!(matches!(res_off, Response::Ack { ok: true, .. }));
        let (scope_off, cfg_off) = saved.take().unwrap();
        assert!(scope_off == Admin);
        assert!(!cfg_off.options.allow_hevc);
        assert!(cfg_off.pre_login_access_enabled);
        assert!(cfg_off.options.allow_uac_control);

        // 3. Unauthenticated / missing caller is rejected.
        let denied = manager.set_permission_with(
            HostPermission::Hevc(true),
            || Err(ServiceError::AccessDenied("unverified".into())),
            || Ok(Some((Admin, admin_cfg.clone()))),
            |_, _| panic!("must not save when caller is unauthorized"),
        );
        assert!(matches!(
            denied,
            Response::Error {
                code: ErrorCode::Unauthorized,
                ..
            }
        ));

        // 4. Missing stored config saves under caller scope with enabled=false.
        let res_fresh = manager.set_permission_with(
            HostPermission::Hevc(true),
            || Ok(console_caller),
            || Ok(None),
            |scope, cfg| {
                saved = Some((scope, cfg.clone()));
                Ok(())
            },
        );
        assert!(matches!(res_fresh, Response::Ack { ok: true, .. }));
        let (scope_fresh, cfg_fresh) = saved.take().unwrap();
        assert!(scope_fresh == console_caller);
        assert!(!cfg_fresh.enabled);
        assert!(cfg_fresh.options.allow_hevc);

        // 5. Changing allow_uac_control on an Admin host still requires Admin.
        let mut uac_opts = admin_cfg.options.clone();
        uac_opts.allow_uac_control = false;
        let uac_denied = manager.set_host_options_with(
            uac_opts,
            || Ok(console_caller),
            || Ok(Some(Admin)),
            |_, _| panic!("non-admin must not change UAC control"),
        );
        assert!(matches!(
            uac_denied,
            Response::Error {
                code: ErrorCode::Unauthorized,
                ..
            }
        ));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn non_owner_console_cannot_modify_auto_lock_or_disarm_on_pre_login_origin_host() {
        let (dir, manager) = temp_manager("prelogin-origin-autolock-disarm");
        let owner = Console([7; 32]);
        let other = Console([3; 32]);
        let deadline = now_unix() + 3600;
        let admin_cfg = HostConfig {
            enabled: true,
            pre_login_access_enabled: true,
            pre_login_origin: Some(PreLoginOrigin::Console([7; 32])),
            pre_login_prev_uac: Some(false),
            options: ServiceHostOptions {
                auto_lock_on_disconnect: true,
                host_disarm_at_unix: Some(deadline),
                ..store::default_host_options()
            },
        };
        *manager.config.lock().unwrap() = admin_cfg.clone();

        // Non-owner console user B is blocked from changing AutoLock or DisarmAt.
        for perm in [
            HostPermission::AutoLock(false),
            HostPermission::AutoLock(true),
            HostPermission::DisarmAt(None),
            HostPermission::DisarmAt(Some(deadline + 600)),
        ] {
            assert_unauthorized(manager.set_permission_with(
                perm,
                || Ok(other),
                || Ok(Some((Admin, admin_cfg.clone()))),
                |_, _| panic!("non-owner console must not modify auto-lock or disarm settings"),
            ));
        }

        // Original console owner A and Admin retain permission, preserving Admin scope.
        for caller in [owner, Admin] {
            let mut saved = None;
            let res = manager.set_permission_with(
                HostPermission::AutoLock(false),
                || Ok(caller),
                || Ok(Some((Admin, admin_cfg.clone()))),
                |scope, cfg| {
                    saved = Some((scope, cfg.clone()));
                    Ok(())
                },
            );
            assert!(matches!(res, Response::Ack { ok: true, .. }));
            let (scope, cfg) = saved.unwrap();
            assert!(scope == Admin);
            assert!(!cfg.options.auto_lock_on_disconnect);

            let mut saved = None;
            let res = manager.set_permission_with(
                HostPermission::DisarmAt(None),
                || Ok(caller),
                || Ok(Some((Admin, admin_cfg.clone()))),
                |scope, cfg| {
                    saved = Some((scope, cfg.clone()));
                    Ok(())
                },
            );
            assert!(matches!(res, Response::Ack { ok: true, .. }));
            let (scope, cfg) = saved.unwrap();
            assert!(scope == Admin);
            assert_eq!(cfg.options.host_disarm_at_unix, None);
        }

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn non_owner_console_cannot_modify_curtain_hevc_or_ghost_pointer_on_pre_login_origin_host() {
        let (dir, manager) = temp_manager("prelogin-origin-display-permissions");
        let owner = Console([7; 32]);
        let other = Console([3; 32]);
        let admin_cfg = HostConfig {
            enabled: true,
            pre_login_access_enabled: true,
            pre_login_origin: Some(PreLoginOrigin::Console([7; 32])),
            pre_login_prev_uac: Some(false),
            options: ServiceHostOptions {
                allow_host_curtain: false,
                allow_hevc: false,
                allow_ghost_pointer: false,
                ..store::default_host_options()
            },
        };
        *manager.config.lock().unwrap() = admin_cfg.clone();

        // Non-owner console user B is rejected with scope_conflict for Curtain, Hevc,
        // and GhostPointer in both directions.
        for perm in [
            HostPermission::Curtain(true),
            HostPermission::Curtain(false),
            HostPermission::Hevc(true),
            HostPermission::Hevc(false),
            HostPermission::GhostPointer(true),
            HostPermission::GhostPointer(false),
        ] {
            assert_unauthorized_reason(
                manager.set_permission_with(
                    perm,
                    || Ok(other),
                    || Ok(Some((Admin, admin_cfg.clone()))),
                    |_, _| panic!("non-owner console must not modify curtain/display permissions"),
                ),
                "host configuration belongs to another account",
            );
        }

        // Original console owner A and Admin still succeed and preserve Admin scope.
        for caller in [owner, Admin] {
            let mut saved = None;
            let res = manager.set_permission_with(
                HostPermission::Curtain(true),
                || Ok(caller),
                || Ok(Some((Admin, admin_cfg.clone()))),
                |scope, cfg| {
                    saved = Some((scope, cfg.clone()));
                    Ok(())
                },
            );
            assert!(matches!(res, Response::Ack { ok: true, .. }));
            let (scope, cfg) = saved.unwrap();
            assert!(scope == Admin);
            assert!(cfg.options.allow_host_curtain);
            assert_eq!(cfg.pre_login_origin, admin_cfg.pre_login_origin);

            let mut saved = None;
            let res = manager.set_permission_with(
                HostPermission::Hevc(true),
                || Ok(caller),
                || Ok(Some((Admin, admin_cfg.clone()))),
                |scope, cfg| {
                    saved = Some((scope, cfg.clone()));
                    Ok(())
                },
            );
            assert!(matches!(res, Response::Ack { ok: true, .. }));
            let (scope, cfg) = saved.unwrap();
            assert!(scope == Admin);
            assert!(cfg.options.allow_hevc);
            assert_eq!(cfg.pre_login_origin, admin_cfg.pre_login_origin);

            let mut saved = None;
            let res = manager.set_permission_with(
                HostPermission::GhostPointer(true),
                || Ok(caller),
                || Ok(Some((Admin, admin_cfg.clone()))),
                |scope, cfg| {
                    saved = Some((scope, cfg.clone()));
                    Ok(())
                },
            );
            assert!(matches!(res, Response::Ack { ok: true, .. }));
            let (scope, cfg) = saved.unwrap();
            assert!(scope == Admin);
            assert!(cfg.options.allow_ghost_pointer);
            assert_eq!(cfg.pre_login_origin, admin_cfg.pre_login_origin);
        }

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unlock_settings_rejects_when_remote_session_connects_during_pbkdf2() {
        let user = Console([1; 32]);
        let _console = store::simulated::Service::start(Some(user));
        let (dir, manager) = user.with_request(|| locked_manager("unlock-connect-race"));
        let live = LiveSession(Mutex::new(None));
        let looks = AtomicU64::new(0);
        let answer = |command: &WorkerCommand| {
            // Look 0: authorize_settings_request -> None (local).
            // Look 1: unlock_settings entry -> None (local).
            // Look 2: unlock_settings pre-commit re-check after PBKDF2 -> remote connected!
            if *command == WorkerCommand::GetSnapshot && looks.fetch_add(1, Ordering::Relaxed) == 2
            {
                *live.0.lock().unwrap() = LiveSession::new().0.into_inner().unwrap();
            }
            live.answer(command)
        };
        capture_commands_from(&manager, answer, || {
            let reply = user.with_request(|| ask_to_unlock(&manager, None));
            assert_state_changed(reply);
        });
        assert!(!manager.settings_access.has_recent_console_proof(
            &manager.store,
            LocalSettingsAuth::PinOnly.required_factors()
        ));
        *live.0.lock().unwrap() = None;
        capture_commands_from(
            &manager,
            |command| live.answer(command),
            || {
                assert!(!manager.settings_snapshot(user).lease_active);
            },
        );
        drop(manager);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn lock_settings_during_gate_snapshot_voids_inflight_unlock() {
        let user = Console([1; 32]);
        let _console = store::simulated::Service::start(Some(user));
        let (dir, manager) = user.with_request(|| locked_manager("unlock-lock-during-gate"));
        let live = LiveSession(Mutex::new(None));
        let looks = AtomicU64::new(0);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let answer = |command: &WorkerCommand| {
            // Look 0 is `authorize_settings_request`'s `active_session_and_pending()`.
            if *command == WorkerCommand::GetSnapshot && looks.fetch_add(1, Ordering::Relaxed) == 0
            {
                entered_tx.send(()).unwrap();
                release_rx.lock().unwrap().recv().unwrap();
            }
            live.answer(command)
        };
        capture_commands_from(&manager, answer, || {
            let gen_before = manager.settings_access.current_invalidation_gen(false);
            std::thread::scope(|scope| {
                let unlock = scope.spawn(|| {
                    as_user(|| assert_state_changed(ask_to_unlock(&manager, None)));
                });
                entered_rx.recv().unwrap();
                // Fire real `lock_settings()` while unlock is blocked in GetSnapshot #0.
                // `lock_settings()` invalidates immediately before touching the worker lock.
                let locker = scope.spawn(|| {
                    as_user(|| {
                        assert!(matches!(
                            manager.lock_settings(),
                            Response::SettingsAccessResponse { .. }
                        ));
                    });
                });
                let started = Instant::now();
                while manager.settings_access.current_invalidation_gen(false) == gen_before {
                    assert!(started.elapsed() < Duration::from_secs(10));
                    std::thread::yield_now();
                }
                release_tx.send(()).unwrap();
                unlock.join().unwrap();
                locker.join().unwrap();
            });
            assert!(!manager.settings_snapshot(user).lease_active);
        });
        assert!(!manager.settings_access.has_recent_console_proof(
            &manager.store,
            LocalSettingsAuth::PinOnly.required_factors()
        ));
        drop(manager);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn lock_settings_while_unlock_waits_on_unlock_or_resume_voids_queued_unlock() {
        let user = Console([1; 32]);
        let _console = store::simulated::Service::start(Some(user));
        let (dir, manager) = user.with_request(|| locked_manager("unlock-lock-while-queued"));
        let live = LiveSession(Mutex::new(None));
        capture_commands_from(
            &manager,
            |command| live.answer(command),
            || {
                let before = manager.unlock_waiting_turn.load(Ordering::Acquire);
                let held_turn = manager.unlock_or_resume.lock().unwrap();
                std::thread::scope(|scope| {
                    let queued_unlock = scope.spawn(|| {
                        as_user(|| assert_state_changed(ask_to_unlock(&manager, None)));
                    });
                    let started = Instant::now();
                    while manager.unlock_waiting_turn.load(Ordering::Acquire) == before {
                        assert!(started.elapsed() < Duration::from_secs(10));
                        std::thread::yield_now();
                    }
                    // `lock_settings()` lands while the queued unlock is waiting on `unlock_or_resume`.
                    assert!(matches!(
                        user.with_request(|| manager.lock_settings()),
                        Response::SettingsAccessResponse { .. }
                    ));
                    drop(held_turn);
                    queued_unlock.join().unwrap();
                });
                assert!(!manager.settings_snapshot(user).lease_active);
            },
        );
        assert!(!manager.settings_access.has_recent_console_proof(
            &manager.store,
            LocalSettingsAuth::PinOnly.required_factors()
        ));
        drop(manager);
        let _ = std::fs::remove_dir_all(dir);
    }
}

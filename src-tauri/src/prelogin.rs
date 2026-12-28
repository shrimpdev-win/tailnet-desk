//! One-click UAC elevation bridge and Tauri commands for pre-login remote access
//! and Tailscale Unattended Mode configuration.
//!
//! Security boundaries:
//! - Every command enforces `commands::main_only(&window)?` so viewer windows can
//!   never trigger UAC prompts or alter machine-wide host settings.
//! - Only the installed service binary (`%ProgramFiles%\TailnetDesk\Service\tailnet-desk-svc.exe`)
//!   is executed, after rejecting reparse points on every path component, rejecting
//!   multi-hardlink files, and verifying a trusted Windows owner
//!   (`SYSTEM`, `Administrators`, or `TrustedInstaller`).
//! - Only fixed `ElevatedServiceAction` arguments and the non-elevated
//!   capability check reach `ShellExecuteExW` or `Command`, never user strings.

use crate::{
    commands::{self, main_only},
    host,
    state::*,
    transport::blocking,
};
use serde::Serialize;
use std::{
    fs::{File, OpenOptions},
    net::Ipv4Addr,
    os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use tailnet_desk_protocol::{
    HostSettingsScope, ServiceIpcRequest as Request, ServiceIpcResponse as Response,
    SettingsAccessSnapshot, TailscaleUnattendedState,
};
use tailnet_desk_service::{
    is_elevated_admin_or_system,
    prelogin::{
        FIREWALL_EXIT_BUSY, FIREWALL_EXIT_FOREIGN_RULE, FIREWALL_EXIT_OWN_RULE_CHANGED,
        FIREWALL_EXIT_TAILSCALE_OFFLINE, FIREWALL_EXIT_TIMED_OUT, FIREWALL_EXIT_UNAUTHORIZED,
        PRELOGIN_EXIT_NOT_ELEVATED, PRELOGIN_EXIT_OK, PRELOGIN_EXIT_PIN_REQUIRED,
        PRELOGIN_EXIT_POLICY_BLOCKED, PRELOGIN_EXIT_SERVICE_UNAVAILABLE,
        PRELOGIN_EXIT_STATE_CHANGED, PRELOGIN_EXIT_TAILSCALE_UNAVAILABLE,
    },
};
use tailnet_desk_tailnet::{detect_tailscale_unattended, installed_service_path};
use tauri::{AppHandle, Manager, WebviewWindow};
use windows::{
    core::{w, HSTRING, PCWSTR},
    Win32::{
        Foundation::{LocalFree, ERROR_CANCELLED, HANDLE, HLOCAL, WAIT_OBJECT_0, WAIT_TIMEOUT},
        Security::{
            Authorization::{ConvertStringSidToSidW, GetSecurityInfo, SE_FILE_OBJECT},
            EqualSid, IsWellKnownSid, WinBuiltinAdministratorsSid, WinLocalSystemSid,
            OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
        },
        Storage::FileSystem::{
            GetFileAttributesW, GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
            FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_SHARE_READ, INVALID_FILE_ATTRIBUTES,
            READ_CONTROL,
        },
        System::{
            Com::{
                CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
            },
            SystemInformation::GetSystemDirectoryW,
            Threading::{
                GetExitCodeProcess, GetProcessId, TerminateProcess, WaitForSingleObject,
                CREATE_NO_WINDOW, INFINITE,
            },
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

const TRUSTED_INSTALLER_SID: &str =
    "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";
const ELEVATED_ACTION_TIMEOUT: Duration = Duration::from_secs(45);
/// Strictly exceeds the helper pre-IPC budget (20s) + service pre-apply cutoff (20s)
/// so pre-mutation timeouts finish cleanly inside this window, while any longer COM
/// mutation transitions into tracked `TimedOutProcess` waiting until the helper exits.
const FIREWALL_ELEVATED_TIMEOUT: Duration = Duration::from_secs(45);
/// How long a helper may go on after the timeout. This strictly exceeds its 180s bounded IPC
/// wait, so a helper that is still there then hangs and is ended.
const FIREWALL_REAPER_MAX_WAIT_MS: u32 = 210_000;

struct PendingFirewallHelper {
    handle: OwnedHandle,
    reconciled: AtomicBool,
}

static PENDING_FIREWALL_HELPER: Mutex<Option<Arc<PendingFirewallHelper>>> = Mutex::new(None);

/// Returns true while a timed-out elevated firewall helper is still running OR
/// its post-exit reconciliation callback has not yet completed under `firewall_gate`.
pub(crate) fn has_live_pending_firewall_helper() -> bool {
    let slot = PENDING_FIREWALL_HELPER
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    slot.as_ref()
        .is_some_and(|pending| !pending.reconciled.load(Ordering::Acquire))
}

struct PendingFirewallClearGuard(Arc<PendingFirewallHelper>);

impl Drop for PendingFirewallClearGuard {
    fn drop(&mut self) {
        self.0.reconciled.store(true, Ordering::Release);
        let mut slot = PENDING_FIREWALL_HELPER
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if slot.as_ref().is_some_and(|cur| Arc::ptr_eq(cur, &self.0)) {
            *slot = None;
        }
    }
}

/// Waits until `process` has really ended, and ends it after `limit_ms`. This app may lack
/// the right to do that, so it goes on waiting then: a helper that wakes up later could still
/// change the firewall. False if Windows cannot tell whether the process has ended.
fn wait_until_ended(process: &OwnedHandle, limit_ms: u32) -> bool {
    let raw = HANDLE(process.as_raw_handle());
    // SAFETY: The borrowed handle stays open for all three calls.
    unsafe {
        if WaitForSingleObject(raw, limit_ms) == WAIT_OBJECT_0 {
            return true;
        }
        if let Err(error) = TerminateProcess(raw, 1) {
            tracing::warn!(%error, "could not end the firewall helper, still waiting for it");
        }
        WaitForSingleObject(raw, INFINITE) == WAIT_OBJECT_0
    }
}

fn track_timed_out_firewall_helper(process: OwnedHandle, on_exit: impl FnOnce() + Send + 'static) {
    let shared = Arc::new(PendingFirewallHelper {
        handle: process,
        reconciled: AtomicBool::new(false),
    });
    {
        let mut slot = PENDING_FIREWALL_HELPER
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *slot = Some(Arc::clone(&shared));
    }
    let watched = Arc::clone(&shared);
    // Run on Tauri's blocking pool (never dropped on transient OS thread spikes, and
    // never invoked inline because the caller still holds `firewall_gate`).
    drop(tauri::async_runtime::spawn_blocking(move || {
        if !wait_until_ended(&watched.handle, FIREWALL_REAPER_MAX_WAIT_MS) {
            // It may still run, so further changes stay refused.
            tracing::error!("lost track of the firewall helper");
            return;
        }
        // Guard guarantees `reconciled = true` and slot cleanup AFTER `on_exit()` finishes
        // (even if `on_exit()` unwinds), keeping follow-up firewall calls serialized until done.
        let _clear = PendingFirewallClearGuard(Arc::clone(&watched));
        on_exit();
    }));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ElevatedServiceAction {
    /// With the number of the state that was on show.
    ConfigurePreLoginOn(Option<u64>),
    ConfigurePreLoginOff,
    EnableTailscaleUnattended,
    ConfigureFirewallOn,
    ConfigureFirewallOff(Option<Ipv4Addr>),
    RecoverSettingsProtection {
        clear_credentials: bool,
    },
    SetSettingsProtection {
        remote: tailnet_desk_protocol::RemoteSettingsAccess,
        local: tailnet_desk_protocol::LocalSettingsAuth,
        expected_revision: u64,
    },
    /// Secure-desktop control and the state the user saw.
    SetUacControl {
        on: bool,
        state: u64,
    },
    /// Relays one allowlisted `ServiceIpcRequest` over a single-use private pipe.
    ElevatedIpc([u8; 16]),
}

fn hex_nonce(bytes: [u8; 16]) -> String {
    let mut out = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn on_off(on: bool) -> &'static str {
    if on {
        "on"
    } else {
        "off"
    }
}

fn remote_flag(r: tailnet_desk_protocol::RemoteSettingsAccess) -> &'static str {
    use tailnet_desk_protocol::RemoteSettingsAccess;
    match r {
        RemoteSettingsAccess::AllowAll => "allow-all",
        RemoteSettingsAccess::TrustedOnly => "trusted-only",
        RemoteSettingsAccess::TrustedWithOtp => "trusted-otp",
        RemoteSettingsAccess::PausedOrLocalOnly => "paused-local",
    }
}

fn local_flag(l: tailnet_desk_protocol::LocalSettingsAuth) -> &'static str {
    use tailnet_desk_protocol::LocalSettingsAuth;
    match l {
        LocalSettingsAuth::Off => "off",
        LocalSettingsAuth::PinOnly => "pin",
        LocalSettingsAuth::TotpOnly => "totp",
        LocalSettingsAuth::PinAndTotp => "pin-totp",
    }
}

impl ElevatedServiceAction {
    pub(crate) fn args_str(self) -> String {
        match self {
            Self::ConfigurePreLoginOn(None) => "--configure-prelogin on".into(),
            Self::ConfigurePreLoginOn(Some(state)) => format!("--configure-prelogin on {state}"),
            Self::ConfigurePreLoginOff => "--configure-prelogin off".into(),
            Self::EnableTailscaleUnattended => "--enable-tailscale-unattended".into(),
            Self::ConfigureFirewallOn => "--configure-firewall on".into(),
            Self::ConfigureFirewallOff(None) => "--configure-firewall off".into(),
            Self::ConfigureFirewallOff(Some(ip)) => format!("--configure-firewall off {ip}"),
            Self::RecoverSettingsProtection { clear_credentials } => format!(
                "--recover-settings-protection {}",
                if clear_credentials { "clear" } else { "keep" }
            ),
            Self::SetSettingsProtection {
                remote,
                local,
                expected_revision,
            } => format!(
                "--set-settings-protection {} {} {expected_revision}",
                remote_flag(remote),
                local_flag(local)
            ),
            Self::SetUacControl { on, state } => {
                format!("--set-host-option allowUacControl {} {state}", on_off(on))
            }
            Self::ElevatedIpc(nonce) => format!("--elevated-ipc {}", hex_nonce(nonce)),
        }
    }

    pub(crate) fn args_vec(self) -> Vec<String> {
        match self {
            Self::ConfigurePreLoginOn(state) => ["--configure-prelogin".into(), "on".into()]
                .into_iter()
                .chain(state.map(|state| state.to_string()))
                .collect(),
            Self::ConfigurePreLoginOff => vec!["--configure-prelogin".into(), "off".into()],
            Self::EnableTailscaleUnattended => vec!["--enable-tailscale-unattended".into()],
            Self::ConfigureFirewallOn => vec!["--configure-firewall".into(), "on".into()],
            Self::ConfigureFirewallOff(None) => {
                vec!["--configure-firewall".into(), "off".into()]
            }
            Self::ConfigureFirewallOff(Some(ip)) => {
                vec!["--configure-firewall".into(), "off".into(), ip.to_string()]
            }
            Self::RecoverSettingsProtection { clear_credentials } => vec![
                "--recover-settings-protection".into(),
                if clear_credentials { "clear" } else { "keep" }.into(),
            ],
            Self::SetSettingsProtection {
                remote,
                local,
                expected_revision,
            } => vec![
                "--set-settings-protection".into(),
                remote_flag(remote).into(),
                local_flag(local).into(),
                expected_revision.to_string(),
            ],
            Self::SetUacControl { on, state } => vec![
                "--set-host-option".into(),
                "allowUacControl".into(),
                on_off(on).into(),
                state.to_string(),
            ],
            Self::ElevatedIpc(nonce) => vec!["--elevated-ipc".into(), hex_nonce(nonce)],
        }
    }
}

#[derive(Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PreLoginStatusDto {
    pub pre_login_access_enabled: bool,
    pub settings_scope: HostSettingsScope,
    pub tailscale_unattended: TailscaleUnattendedState,
    pub unattended_pin_configured: bool,
    pub allow_uac_control: bool,
    pub service_running: bool,
}

fn system_directory() -> R<PathBuf> {
    let mut buf = vec![0u16; 260];
    // SAFETY: GetSystemDirectoryW writes at most buf.len() UTF-16 code units.
    let len = unsafe { GetSystemDirectoryW(Some(&mut buf)) } as usize;
    if len == 0 || len >= buf.len() {
        return Err("[td:prelogin.failed] System directory unavailable".into());
    }
    Ok(PathBuf::from(String::from_utf16_lossy(&buf[..len])))
}

fn check_no_reparse_in_chain(path: &Path) -> R<()> {
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component);
        // Skip drive prefix / root dir (e.g. `C:\`) which may be a volume mount point.
        if matches!(
            component,
            std::path::Component::Prefix(_) | std::path::Component::RootDir
        ) {
            continue;
        }
        let wide = HSTRING::from(current.as_os_str());
        // SAFETY: GetFileAttributesW reads the NUL-terminated path without mutating it.
        let attrs = unsafe { GetFileAttributesW(&wide) };
        if attrs == INVALID_FILE_ATTRIBUTES {
            return Err("[td:service.unavailable] Service executable not found".into());
        }
        if attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return Err("[td:prelogin.untrustedBinary] Reparse point rejected".into());
        }
    }
    Ok(())
}

fn is_trusted_owner_sid(owner: PSID) -> bool {
    if owner.0.is_null() {
        return false;
    }
    // SAFETY: owner points inside a valid security descriptor owned by the caller.
    unsafe {
        if IsWellKnownSid(owner, WinLocalSystemSid).as_bool()
            || IsWellKnownSid(owner, WinBuiltinAdministratorsSid).as_bool()
        {
            return true;
        }
        let mut ti_sid = PSID::default();
        if ConvertStringSidToSidW(&HSTRING::from(TRUSTED_INSTALLER_SID), &mut ti_sid).is_ok() {
            let matched = EqualSid(owner, ti_sid).is_ok();
            let _ = LocalFree(HLOCAL(ti_sid.0));
            return matched;
        }
        false
    }
}

pub(crate) fn verify_service_exe_path(path: &Path, require_trusted_owner: bool) -> R<File> {
    if !path.is_absolute() {
        return Err("[td:prelogin.untrustedBinary] Relative path rejected".into());
    }
    check_no_reparse_in_chain(path)?;
    // P2-8: Hold FILE_READ_DATA with FILE_SHARE_READ only (no WRITE/DELETE share)
    // until execution completes so the verified binary cannot be swapped in place.
    let file = OpenOptions::new()
        .access_mode(FILE_READ_DATA.0 | FILE_READ_ATTRIBUTES.0 | READ_CONTROL.0)
        .share_mode(FILE_SHARE_READ.0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)
        .map_err(|_| "[td:service.unavailable] Service executable unavailable")?;

    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `file` is open and valid for the duration of the query.
    unsafe {
        GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info)
            .map_err(|_| "[td:prelogin.untrustedBinary] Failed to inspect service binary")?;
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
        || info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0
        || info.nNumberOfLinks != 1
    {
        return Err("[td:prelogin.untrustedBinary] Invalid or linked service executable".into());
    }
    if require_trusted_owner {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        let mut owner = PSID::default();
        // SAFETY: `owner` borrows `sd`, which is freed with LocalFree before returning.
        let trusted = unsafe {
            GetSecurityInfo(
                HANDLE(file.as_raw_handle()),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                Some(&mut owner),
                None,
                None,
                None,
                Some(&mut sd),
            )
            .ok()
            .map_err(|_| "[td:prelogin.untrustedBinary] Failed to read binary owner")?;
            let ok = is_trusted_owner_sid(owner);
            let _ = LocalFree(HLOCAL(sd.0));
            ok
        };
        if !trusted {
            return Err("[td:prelogin.untrustedBinary] Untrusted service binary owner".into());
        }
    }
    Ok(file)
}

fn resolve_trusted_service_exe() -> R<(PathBuf, File)> {
    let exe = installed_service_path()
        .map_err(|_| "[td:service.unavailable] Installed TailnetDesk service not found")?;
    let pinned = verify_service_exe_path(&exe, true)?;
    Ok((exe, pinned))
}

/// `PRELOGIN_EXIT_UNCLEAR` of the service: turning it on failed, and it may be on now. The
/// state is read again then, and is unknown if that fails too.
const PRELOGIN_EXIT_UNCLEAR: i32 = 29;

fn map_prelogin_exit_code(code: i32) -> R<()> {
    use crate::settings_access as sa;
    use tailnet_desk_service::prelogin::{
        SETTINGS_PROTECT_EXIT_AUTH_REQUIRED, SETTINGS_PROTECT_EXIT_FILE_IN_USE,
        SETTINGS_PROTECT_EXIT_LOCKED, SETTINGS_PROTECT_EXIT_NO_OTP, SETTINGS_PROTECT_EXIT_NO_PIN,
        SETTINGS_PROTECT_EXIT_RECOVERY_REQUIRED,
    };
    match code {
        PRELOGIN_EXIT_OK => Ok(()),
        PRELOGIN_EXIT_NOT_ELEVATED => {
            Err("[td:prelogin.notElevated] Administrator elevation required".into())
        }
        PRELOGIN_EXIT_SERVICE_UNAVAILABLE => {
            Err("[td:service.unavailable] Service unavailable".into())
        }
        PRELOGIN_EXIT_PIN_REQUIRED => {
            Err("[td:prelogin.pinRequired] Set an unattended PIN first".into())
        }
        PRELOGIN_EXIT_POLICY_BLOCKED => {
            Err("[td:prelogin.policyBlocked] Tailscale UnattendedMode is blocked by policy".into())
        }
        PRELOGIN_EXIT_TAILSCALE_UNAVAILABLE => Err(
            "[td:prelogin.tailscaleUnavailable] Tailscale Unattended configuration failed".into(),
        ),
        PRELOGIN_EXIT_UNCLEAR => Err(PRELOGIN_UNCLEAR_ERR.into()),
        PRELOGIN_EXIT_STATE_CHANGED => Err(host::bridge::STATE_CHANGED.into()),
        SETTINGS_PROTECT_EXIT_AUTH_REQUIRED => Err(sa::SETTINGS_AUTH_REQUIRED.into()),
        SETTINGS_PROTECT_EXIT_NO_PIN => Err(sa::SETTINGS_PIN_REQUIRED.into()),
        SETTINGS_PROTECT_EXIT_NO_OTP => Err(host::security::TOTP_NOT_CONFIGURED.into()),
        SETTINGS_PROTECT_EXIT_RECOVERY_REQUIRED => Err(sa::SETTINGS_RECOVERY_REQUIRED.into()),
        SETTINGS_PROTECT_EXIT_LOCKED => Err(sa::SETTINGS_LOCKED.into()),
        SETTINGS_PROTECT_EXIT_FILE_IN_USE => Err(host::bridge::FILE_IN_USE.into()),
        _ => Err("[td:prelogin.failed] Failed to update pre-login remote access".into()),
    }
}

fn map_firewall_exit_code(code: i32) -> R<()> {
    match code {
        PRELOGIN_EXIT_OK => Ok(()),
        PRELOGIN_EXIT_NOT_ELEVATED | FIREWALL_EXIT_UNAUTHORIZED => {
            Err("[td:firewall.unauthorized] Firewall permission denied".into())
        }
        PRELOGIN_EXIT_SERVICE_UNAVAILABLE => {
            Err("[td:service.unavailable] Service unavailable".into())
        }
        FIREWALL_EXIT_FOREIGN_RULE => {
            Err("[td:firewall.foreignRule] Conflicting firewall rule".into())
        }
        FIREWALL_EXIT_OWN_RULE_CHANGED => {
            Err("[td:firewall.ownRuleChanged] The TailnetDesk firewall rule was changed".into())
        }
        FIREWALL_EXIT_TAILSCALE_OFFLINE => {
            Err("[td:firewall.tailscaleOffline] Tailscale adapter unavailable".into())
        }
        FIREWALL_EXIT_BUSY => Err(FIREWALL_BUSY_ERR.into()),
        FIREWALL_EXIT_TIMED_OUT => {
            Err("[td:firewall.timeout] Firewall update timed out; verify current status".into())
        }
        _ => Err("[td:firewall.failed] Firewall update failed".into()),
    }
}

enum ElevationOutcome {
    Exited(i32),
    UacCancelled,
    Timeout,
    TimedOutProcess(OwnedHandle),
    Failed,
}

pub(crate) const UAC_CANCELLED: &str = "[td:prelogin.uacCancelled] UAC elevation cancelled";
pub(crate) const ELEVATION_FAILED: &str =
    "[td:host.elevationFailed] Could not start the administrator helper";
/// Exit 11 is returned before the helper hands the request to the service.
/// An ordinary broken pipe, by contrast, may follow a successful write.
pub(crate) const ELEVATION_OFFLINE: &str =
    "[td:service.unavailable] Administrator helper could not reach the service";
pub(crate) const ELEVATION_UNCLEAR: &str =
    "[td:host.elevationUnclear] Could not confirm the change";
const PRELOGIN_TIMEOUT_ERR: &str =
    "[td:prelogin.timeout] Elevated configuration timed out; verify current status";
const PRELOGIN_UNCLEAR_ERR: &str =
    "[td:prelogin.unclear] Pre-login remote access may be on or off; check again";
const FIREWALL_TIMEOUT_ERR: &str =
    "[td:firewall.timeout] Firewall update timed out; waiting for completion";
const FIREWALL_BUSY_ERR: &str = "[td:firewall.busy] Firewall update already in progress";

fn wait_for_process_exit(handle: OwnedHandle, timeout: Duration) -> ElevationOutcome {
    let raw = HANDLE(handle.as_raw_handle());
    let deadline = Instant::now() + timeout;
    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return ElevationOutcome::TimedOutProcess(handle);
        };
        let wait_ms = remaining.as_millis().min(200) as u32;
        // SAFETY: `handle` remains owned and live for both Win32 calls.
        unsafe {
            match WaitForSingleObject(raw, wait_ms) {
                WAIT_TIMEOUT => continue,
                WAIT_OBJECT_0 => {
                    let mut code = 0u32;
                    if GetExitCodeProcess(raw, &mut code).is_err() {
                        return ElevationOutcome::Failed;
                    }
                    return ElevationOutcome::Exited(code as i32);
                }
                _ => return ElevationOutcome::Failed,
            }
        }
    }
}

fn spawn_via_runas(
    exe: &Path,
    action: ElevatedServiceAction,
) -> Result<OwnedHandle, ElevationOutcome> {
    let exe_owned = exe.to_path_buf();
    let dir = system_directory().map_err(|_| ElevationOutcome::Failed)?;
    // Run ShellExecuteExW on a fresh STA thread so COM apartment state never clashes
    // with Tokio blocking threads.
    let handle = thread::Builder::new()
        .name("td-elevated-uac".into())
        .spawn(move || {
            let exe_w = HSTRING::from(exe_owned.as_os_str());
            let params_w = HSTRING::from(action.args_str());
            let dir_w = HSTRING::from(dir.as_os_str());
            let mut info = SHELLEXECUTEINFOW {
                cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
                fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
                lpVerb: w!("runas"),
                lpFile: PCWSTR(exe_w.as_ptr()),
                lpParameters: PCWSTR(params_w.as_ptr()),
                lpDirectory: PCWSTR(dir_w.as_ptr()),
                nShow: SW_HIDE.0,
                ..Default::default()
            };
            // SAFETY: Fresh STA apartment; the buffers live through ShellExecuteExW.
            let exec = unsafe {
                CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE)
                    .ok()
                    .map_err(|_| ElevationOutcome::Failed)?;
                let res = ShellExecuteExW(&mut info);
                CoUninitialize();
                res
            };
            match exec {
                Err(e) if e.code() == ERROR_CANCELLED.to_hresult() => {
                    Err(ElevationOutcome::UacCancelled)
                }
                Err(_) => Err(ElevationOutcome::Failed),
                Ok(()) if info.hProcess.is_invalid() => Err(ElevationOutcome::Failed),
                // SAFETY: SEE_MASK_NOCLOSEPROCESS transfers ownership of hProcess to us.
                Ok(()) => Ok(unsafe { OwnedHandle::from_raw_handle(info.hProcess.0) }),
            }
        })
        .map_err(|_| ElevationOutcome::Failed)?;
    handle.join().unwrap_or(Err(ElevationOutcome::Failed))
}

fn run_direct(
    exe: &Path,
    args: &[impl AsRef<std::ffi::OsStr>],
    timeout: Duration,
    track_timeout: bool,
) -> ElevationOutcome {
    let Ok(dir) = system_directory() else {
        return ElevationOutcome::Failed;
    };
    let Ok(mut child) = Command::new(exe)
        .args(args)
        .current_dir(dir)
        .creation_flags(CREATE_NO_WINDOW.0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return ElevationOutcome::Failed;
    };
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return ElevationOutcome::Exited(status.code().unwrap_or(1)),
            Ok(None) => {}
            Err(_) => return ElevationOutcome::Failed,
        }
        if Instant::now() >= deadline {
            if track_timeout {
                return ElevationOutcome::TimedOutProcess(OwnedHandle::from(child));
            }
            let _ = child.kill();
            let _ = child.wait();
            return ElevationOutcome::Timeout;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn run_elevated_action_outcome(
    action: ElevatedServiceAction,
    timeout: Duration,
) -> R<ElevationOutcome> {
    let (exe, _pinned) = resolve_trusted_service_exe()?;
    let outcome = if is_elevated_admin_or_system() {
        let firewall = matches!(
            action,
            ElevatedServiceAction::ConfigureFirewallOn
                | ElevatedServiceAction::ConfigureFirewallOff(_)
        );
        run_direct(&exe, &action.args_vec(), timeout, firewall)
    } else {
        match spawn_via_runas(&exe, action) {
            Ok(process) => wait_for_process_exit(process, timeout),
            Err(outcome) => outcome,
        }
    };
    Ok(outcome)
}

pub(crate) fn run_elevated_service_action(action: ElevatedServiceAction) -> R<()> {
    match run_elevated_action_outcome(action, ELEVATED_ACTION_TIMEOUT)? {
        ElevationOutcome::Exited(code) => map_prelogin_exit_code(code),
        ElevationOutcome::UacCancelled => Err(UAC_CANCELLED.into()),
        ElevationOutcome::Timeout | ElevationOutcome::TimedOutProcess(_) => {
            Err(PRELOGIN_TIMEOUT_ERR.into())
        }
        ElevationOutcome::Failed => {
            Err("[td:prelogin.failed] Failed to update pre-login remote access".into())
        }
    }
}

pub(crate) fn run_elevated_settings_protection_action(action: ElevatedServiceAction) -> R<()> {
    settings_protection_result(run_elevated_action_outcome(
        action,
        ELEVATED_ACTION_TIMEOUT,
    )?)
}

/// The running service and the installed helper may be from different
/// releases during an upgrade. The version alone cannot attest the helper.
fn require_ipc_support(version: &str, probe: impl FnOnce() -> ElevationOutcome) -> R<()> {
    use tailnet_desk_service::prelogin::{
        ELEVATED_IPC_SUPPORTED, PRELOGIN_EXIT_ERROR, PRELOGIN_EXIT_INVALID_ARGS,
    };
    if crate::update_check::parse_semver(version).is_none_or(|v| v < (1, 4, 0)) {
        return Err(host::bridge::SERVICE_OUTDATED.into());
    }
    match probe() {
        ElevationOutcome::Exited(ELEVATED_IPC_SUPPORTED) => Ok(()),
        // Older executables reject an unknown switch with the usage exit code.
        ElevationOutcome::Exited(PRELOGIN_EXIT_ERROR | PRELOGIN_EXIT_INVALID_ARGS) => {
            Err(host::bridge::SERVICE_OUTDATED.into())
        }
        _ => Err(ELEVATION_FAILED.into()),
    }
}

/// Elevates the verified service binary via UAC ONLY after a normal console-user
/// IPC call receives `ADMIN_REQUIRED`, relaying one allowlisted `ServiceIpcRequest`
/// over a single-use private named pipe (zero user strings or secrets on argv).
pub(crate) fn run_elevated_ipc_request(request: &Request) -> R<Response> {
    use rand::{rngs::OsRng, RngCore};
    use tailnet_desk_service::prelogin::{
        create_elevated_ipc_pipe, exchange_elevated_ipc, is_elevated_ipc_allowed,
    };

    if !is_elevated_ipc_allowed(request) || is_elevated_admin_or_system() {
        return Err(host::bridge::ADMIN_REQUIRED.into());
    }
    let status = tailnet_desk_service::ServiceIpcClient::default_pipe()
        .request(&Request::GetStatus)
        .map_err(|_| ELEVATION_OFFLINE)?;
    let Response::Status {
        running_as_system: true,
        version,
        settings_protection_supported,
        ..
    } = status
    else {
        return Err(ELEVATION_OFFLINE.into());
    };
    if !settings_protection_supported {
        return Err(host::bridge::SERVICE_OUTDATED.into());
    }
    let (exe, _pinned) = resolve_trusted_service_exe().map_err(|_| ELEVATION_FAILED)?;
    // Use the same pinned file for the non-elevated probe and the UAC launch.
    // No pipe, nonce, credential or user-provided argument is needed to probe.
    require_ipc_support(&version, || {
        run_direct(
            &exe,
            &["--supports-elevated-ipc"],
            Duration::from_secs(5),
            false,
        )
    })?;
    let mut nonce = [0u8; 16];
    OsRng
        .try_fill_bytes(&mut nonce)
        .map_err(|_| ELEVATION_FAILED)?;
    let pipe = create_elevated_ipc_pipe(&hex_nonce(nonce)).map_err(|_| ELEVATION_FAILED)?;
    let process = match spawn_via_runas(&exe, ElevatedServiceAction::ElevatedIpc(nonce)) {
        Ok(process) => process,
        Err(ElevationOutcome::UacCancelled) => return Err(UAC_CANCELLED.into()),
        Err(_) => return Err(ELEVATION_FAILED.into()),
    };

    // Send nothing until Windows returns the handle of the approved process.
    // Keeping that handle open prevents PID reuse during the exchange.
    // SAFETY: `process` owns the live handle supplied by ShellExecuteExW.
    let pid = unsafe { GetProcessId(HANDLE(process.as_raw_handle())) };
    if pid == 0 {
        return Err(ELEVATION_FAILED.into());
    }
    let deadline = Instant::now() + ELEVATED_ACTION_TIMEOUT;
    let expired = || Instant::now() >= deadline;
    let stopped = || {
        // SAFETY: the synchronous exchange borrows the process handle.
        expired()
            || unsafe { WaitForSingleObject(HANDLE(process.as_raw_handle()), 0) } != WAIT_TIMEOUT
    };
    let mut sending = false;
    let reply = exchange_elevated_ipc(
        &pipe,
        request,
        pid,
        &stopped,
        &expired,
        ELEVATED_ACTION_TIMEOUT,
        || sending = true,
    );
    drop(pipe);
    let outcome =
        wait_for_process_exit(process, deadline.saturating_duration_since(Instant::now()));
    elevated_ipc_result(outcome, sending, reply.ok())
}

fn elevated_ipc_result(
    outcome: ElevationOutcome,
    sending: bool,
    reply: Option<Response>,
) -> R<Response> {
    use tailnet_desk_service::prelogin::{PRELOGIN_EXIT_ERROR, PRELOGIN_EXIT_INVALID_ARGS};
    use zeroize::Zeroize;
    let error = match outcome {
        ElevationOutcome::Exited(PRELOGIN_EXIT_INVALID_ARGS) => host::bridge::SERVICE_OUTDATED,
        ElevationOutcome::Exited(PRELOGIN_EXIT_NOT_ELEVATED) => host::bridge::ADMIN_REQUIRED,
        ElevationOutcome::Exited(PRELOGIN_EXIT_SERVICE_UNAVAILABLE) => ELEVATION_OFFLINE,
        ElevationOutcome::UacCancelled => UAC_CANCELLED,
        // A helper that never received a request cannot have changed the
        // service. In particular, do not shadow tighter rules or evict peers.
        ElevationOutcome::Exited(PRELOGIN_EXIT_ERROR) if !sending => host::bridge::SERVICE_OUTDATED,
        _ if !sending => ELEVATION_FAILED,
        ElevationOutcome::Exited(PRELOGIN_EXIT_OK) => {
            return reply.ok_or_else(|| ELEVATION_UNCLEAR.into());
        }
        ElevationOutcome::Timeout | ElevationOutcome::TimedOutProcess(_) => PRELOGIN_TIMEOUT_ERR,
        ElevationOutcome::Exited(_) | ElevationOutcome::Failed => ELEVATION_UNCLEAR,
    };
    // A late or unconfirmed reply never reaches the DTOs that normally wipe it.
    match reply {
        Some(Response::TotpSetupChallenge {
            mut secret_base32,
            mut otpauth_uri,
            mut qr_svg,
        }) => {
            secret_base32.zeroize();
            otpauth_uri.zeroize();
            qr_svg.zeroize();
        }
        Some(Response::OneTimeCodeIssuedResponse { mut issued }) => issued.code.zeroize(),
        _ => {}
    }
    Err(error.into())
}

/// Whether an option was changed. What the service shows can tell it.
pub(crate) const OPTION_UNCLEAR: &str = "[td:prelogin.unclear] The option may have changed";

/// Ask Windows for consent to change secure-desktop control.
pub(crate) fn change_uac_control_as_admin(on: bool, state: u64) -> R<()> {
    let action = ElevatedServiceAction::SetUacControl { on, state };
    option_result(run_elevated_action_outcome(
        action,
        ELEVATED_ACTION_TIMEOUT,
    )?)
}

fn option_result(outcome: ElevationOutcome) -> R<()> {
    use tailnet_desk_service::prelogin::{
        HOST_OPTION_EXIT_OUTDATED, PRELOGIN_EXIT_ERROR, PRELOGIN_EXIT_INVALID_ARGS,
        SETTINGS_PROTECT_EXIT_UNCLEAR,
    };
    match outcome {
        ElevationOutcome::Exited(HOST_OPTION_EXIT_OUTDATED) => {
            Err(host::bridge::SERVICE_OUTDATED.into())
        }
        ElevationOutcome::Exited(PRELOGIN_EXIT_STATE_CHANGED) => {
            Err(host::bridge::STATE_CHANGED.into())
        }
        ElevationOutcome::Exited(SETTINGS_PROTECT_EXIT_UNCLEAR)
        | ElevationOutcome::Timeout
        | ElevationOutcome::TimedOutProcess(_) => Err(OPTION_UNCLEAR.into()),
        ElevationOutcome::Exited(PRELOGIN_EXIT_ERROR | PRELOGIN_EXIT_INVALID_ARGS)
        | ElevationOutcome::Failed => Err("[td:prelogin.failed] The option was not changed".into()),
        other => settings_protection_result(other),
    }
}

/// Not a failure: all of the recovery is done.
const PIN_WORKS_ERR: &str =
    "[td:settings.recoveryPinWorks] Recovery is done. The PIN works again and was kept";

fn settings_protection_result(outcome: ElevationOutcome) -> R<()> {
    use crate::settings_access as sa;
    use tailnet_desk_service::prelogin::{
        PRELOGIN_EXIT_NOT_ELEVATED, PRELOGIN_EXIT_OK, PRELOGIN_EXIT_SERVICE_UNAVAILABLE,
        SETTINGS_PROTECT_EXIT_ACTIVE_SESSION, SETTINGS_PROTECT_EXIT_AUTH_REQUIRED,
        SETTINGS_PROTECT_EXIT_FILE_IN_USE, SETTINGS_PROTECT_EXIT_LOCKED,
        SETTINGS_PROTECT_EXIT_NO_OTP, SETTINGS_PROTECT_EXIT_NO_PIN,
        SETTINGS_PROTECT_EXIT_PIN_WORKS, SETTINGS_PROTECT_EXIT_PROOF_REQUIRED,
        SETTINGS_PROTECT_EXIT_RECOVERY_INCOMPLETE, SETTINGS_PROTECT_EXIT_RECOVERY_REQUIRED,
        SETTINGS_PROTECT_EXIT_REVISION_CONFLICT, SETTINGS_PROTECT_EXIT_UNCLEAR,
    };
    match outcome {
        ElevationOutcome::Exited(PRELOGIN_EXIT_OK) => Ok(()),
        ElevationOutcome::Exited(SETTINGS_PROTECT_EXIT_AUTH_REQUIRED) => {
            Err(sa::SETTINGS_AUTH_REQUIRED.into())
        }
        ElevationOutcome::Exited(SETTINGS_PROTECT_EXIT_NO_PIN) => {
            Err(sa::SETTINGS_PIN_REQUIRED.into())
        }
        ElevationOutcome::Exited(SETTINGS_PROTECT_EXIT_NO_OTP) => {
            Err(crate::host::security::TOTP_NOT_CONFIGURED.into())
        }
        ElevationOutcome::Exited(SETTINGS_PROTECT_EXIT_RECOVERY_REQUIRED) => {
            Err(sa::SETTINGS_RECOVERY_REQUIRED.into())
        }
        ElevationOutcome::Exited(SETTINGS_PROTECT_EXIT_LOCKED) => Err(sa::SETTINGS_LOCKED.into()),
        ElevationOutcome::Exited(SETTINGS_PROTECT_EXIT_ACTIVE_SESSION) => {
            Err(sa::SETTINGS_ACTIVE_SESSION.into())
        }
        ElevationOutcome::Exited(SETTINGS_PROTECT_EXIT_PROOF_REQUIRED) => {
            Err(sa::SETTINGS_PROOF_REQUIRED.into())
        }
        ElevationOutcome::Exited(SETTINGS_PROTECT_EXIT_REVISION_CONFLICT) => {
            Err(sa::SETTINGS_REVISION_CONFLICT.into())
        }
        ElevationOutcome::Exited(SETTINGS_PROTECT_EXIT_RECOVERY_INCOMPLETE) => {
            Err(sa::SETTINGS_RECOVERY_INCOMPLETE.into())
        }
        ElevationOutcome::Exited(SETTINGS_PROTECT_EXIT_FILE_IN_USE) => {
            Err(crate::host::bridge::FILE_IN_USE.into())
        }
        ElevationOutcome::Exited(SETTINGS_PROTECT_EXIT_PIN_WORKS) => Err(PIN_WORKS_ERR.into()),
        ElevationOutcome::Exited(PRELOGIN_EXIT_NOT_ELEVATED) => {
            Err(crate::host::bridge::ADMIN_REQUIRED.into())
        }
        ElevationOutcome::Exited(PRELOGIN_EXIT_SERVICE_UNAVAILABLE) => {
            Err("[td:service.unavailable] Service unavailable".into())
        }
        ElevationOutcome::Exited(SETTINGS_PROTECT_EXIT_UNCLEAR) => Err(sa::SETTINGS_TIMEOUT.into()),
        ElevationOutcome::Exited(_) | ElevationOutcome::Failed => Err(sa::SETTINGS_FAILED.into()),
        ElevationOutcome::UacCancelled => Err(UAC_CANCELLED.into()),
        ElevationOutcome::Timeout | ElevationOutcome::TimedOutProcess(_) => {
            Err(sa::SETTINGS_TIMEOUT.into())
        }
    }
}

pub(crate) fn run_elevated_firewall_action(
    enabled: bool,
    saved_ip: Option<Ipv4Addr>,
    on_late_exit: impl FnOnce() + Send + 'static,
) -> R<()> {
    if has_live_pending_firewall_helper() {
        return Err(FIREWALL_BUSY_ERR.into());
    }
    let action = if enabled {
        ElevatedServiceAction::ConfigureFirewallOn
    } else {
        ElevatedServiceAction::ConfigureFirewallOff(
            saved_ip.filter(|ip| tailnet_desk_tailnet::is_tailscale_ipv4(*ip)),
        )
    };
    match run_elevated_action_outcome(action, FIREWALL_ELEVATED_TIMEOUT)? {
        ElevationOutcome::Exited(code) => map_firewall_exit_code(code),
        ElevationOutcome::UacCancelled => {
            Err("[td:firewall.uacCancelled] UAC elevation cancelled".into())
        }
        ElevationOutcome::TimedOutProcess(process) => {
            // Keep tracking the elevated process until it exits so overlapping
            // firewall changes are blocked and final state is resynced on exit.
            track_timed_out_firewall_helper(process, on_late_exit);
            Err(FIREWALL_TIMEOUT_ERR.into())
        }
        ElevationOutcome::Timeout => Err(FIREWALL_TIMEOUT_ERR.into()),
        ElevationOutcome::Failed => Err("[td:firewall.failed] Firewall update failed".into()),
    }
}

/// A pre-login change belongs exclusively to the service. A standalone
/// Tailscale change may use a local probe, but never after a service error.
fn refresh_host_state(app: &AppHandle, local_age: Option<Duration>) -> R<(HostConfigDto, bool)> {
    match host::bridge::run(app, |_| Some(Request::RefreshPreLoginStatus)) {
        Ok(Some((snapshot, _))) => return Ok((snapshot.config, true)),
        Err(error) => {
            // Older services may only support GetHostSnapshot.
            return host::bridge::run(app, |_| None)?
                .map(|(snapshot, _)| (snapshot.config, true))
                .ok_or(error);
        }
        Ok(None) => {}
    }
    let max_age = local_age.ok_or(host::bridge::UNAVAILABLE)?;
    let state = app.state::<AppState>();
    let cached = state
        .lock()?
        .local_tailscale_unattended_at
        .is_some_and(|at| at.elapsed() < max_age);
    if !cached {
        let ts = detect_tailscale_unattended();
        let mut inner = state.lock()?;
        inner.local_tailscale_unattended = ts;
        inner.local_tailscale_unattended_at = Some(Instant::now());
    }
    let cfg = state.lock()?.config();
    commands::host_changed(app);
    Ok((cfg, false))
}

/// Host state for a command response. The launcher replaces its whole host state
/// with it, and the local fallback (`Inner::config()`) lacks the settings gate.
/// Call without the state lock: reading the gate takes it.
fn host_response(app: &AppHandle, pre_login: Option<bool>) -> R<HostConfigDto> {
    let (config, _) = refresh_host_state(app, pre_login.is_none().then_some(Duration::ZERO))?;
    match pre_login {
        Some(wanted) if config.pre_login_access_enabled != wanted => {
            return Err(PRELOGIN_UNCLEAR_ERR.into());
        }
        None if !config.tailscale_unattended.is_enabled() => {
            return Err(ELEVATION_UNCLEAR.into());
        }
        _ => {}
    }
    Ok(fill_settings_access(config, || {
        crate::settings_access::current_access_snapshot(app)
    }))
}

fn fill_settings_access(
    mut config: HostConfigDto,
    access: impl FnOnce() -> SettingsAccessSnapshot,
) -> HostConfigDto {
    // A gate evaluated by the service is authoritative. Never replace it.
    config.settings_access.get_or_insert_with(access);
    config
}

#[tauri::command]
pub async fn get_pre_login_status(app: AppHandle, window: WebviewWindow) -> R<PreLoginStatusDto> {
    main_only(&window)?;
    blocking(move || {
        let (cfg, service_running) = refresh_host_state(&app, Some(Duration::from_secs(2)))?;
        Ok(PreLoginStatusDto {
            pre_login_access_enabled: cfg.pre_login_access_enabled,
            settings_scope: cfg.settings_scope,
            tailscale_unattended: cfg.tailscale_unattended,
            unattended_pin_configured: cfg.unattended_pin_configured,
            allow_uac_control: cfg.allow_uac_control,
            service_running,
        })
    })
    .await
}

/// After a change that may have been made, the first reading has to be the one that marks
/// the state as unknown if it fails. Any other would show the old state once more.
fn read_after_failure(error: &str, recheck: impl FnOnce(), refresh: impl FnOnce()) {
    if [PRELOGIN_UNCLEAR_ERR, PRELOGIN_TIMEOUT_ERR].contains(&error) {
        recheck();
    }
    refresh();
}

#[tauri::command]
pub async fn set_pre_login_access(
    app: AppHandle,
    window: WebviewWindow,
    enabled: bool,
    state: Option<String>,
) -> R<HostConfigDto> {
    main_only(&window)?;
    blocking(move || {
        crate::settings_access::ensure_settings_allowed(
            &app,
            crate::settings_access::toggle_operation(enabled),
        )?;
        let mut action = ElevatedServiceAction::ConfigurePreLoginOff;
        if enabled {
            // Fast pre-flight check to guide the user before prompting UAC.
            // The elevated helper still enforces all checks authoritatively.
            let (current, _) = refresh_host_state(&app, None)?;
            if state.as_ref() != Some(&current.state) {
                commands::host_changed(&app);
                return Err(host::bridge::STATE_CHANGED.into());
            }
            if !current.unattended_pin_configured {
                return Err("[td:prelogin.pinRequired] Set an unattended PIN first".into());
            }
            if current.tailscale_unattended == TailscaleUnattendedState::BlockedByPolicy {
                return Err(
                    "[td:prelogin.policyBlocked] Tailscale UnattendedMode is blocked by policy"
                        .into(),
                );
            }
            action = ElevatedServiceAction::ConfigurePreLoginOn(current.service_state());
        }
        if let Err(err) = run_elevated_service_action(action) {
            // P2-5: Always resynchronize host state even after timeout/failure so UI
            // reflects any commit that landed around the timeout boundary.
            read_after_failure(
                &err,
                || drop(host::bridge::recheck(&app)),
                || drop(refresh_host_state(&app, None)),
            );
            return Err(err);
        }
        host_response(&app, Some(enabled))
    })
    .await
}

#[tauri::command]
pub async fn enable_tailscale_unattended(
    app: AppHandle,
    window: WebviewWindow,
) -> R<HostConfigDto> {
    main_only(&window)?;
    blocking(move || {
        crate::settings_access::ensure_settings_allowed(
            &app,
            crate::settings_access::toggle_operation(true),
        )?;
        if let Err(err) =
            run_elevated_service_action(ElevatedServiceAction::EnableTailscaleUnattended)
        {
            read_after_failure(
                &err,
                || drop(host::bridge::recheck(&app)),
                || drop(refresh_host_state(&app, Some(Duration::ZERO))),
            );
            return Err(err);
        }
        host_response(&app, None)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn an_unclear_change_is_rechecked_before_anything_else_is_shown() {
        let order = |error: &str| {
            let seen = std::cell::RefCell::new(Vec::new());
            read_after_failure(
                error,
                || seen.borrow_mut().push("recheck"),
                || seen.borrow_mut().push("refresh"),
            );
            seen.into_inner()
        };
        for unclear in [PRELOGIN_UNCLEAR_ERR, PRELOGIN_TIMEOUT_ERR] {
            assert_eq!(order(unclear), ["recheck", "refresh"]);
        }
        assert_eq!(order("[td:prelogin.uacCancelled] cancelled"), ["refresh"]);
    }

    #[test]
    fn local_fallback_response_carries_the_settings_gate_and_keeps_a_service_gate() {
        let state = AppState::default();
        let bare = state.lock().unwrap().config();
        assert!(bare.settings_access.is_none());
        let local = SettingsAccessSnapshot {
            host_unix: Some(1),
            ..Default::default()
        };
        let filled = fill_settings_access(bare, || {
            // The gate is read after the state lock is released.
            drop(state.lock().unwrap());
            local
        });
        assert_eq!(filled.settings_access, Some(local));
        let kept = fill_settings_access(filled, || panic!("service gate replaced"));
        assert_eq!(kept.settings_access, Some(local));
    }

    #[test]
    fn elevated_ipc_checks_the_running_service_and_the_pinned_helper_before_uac() {
        use tailnet_desk_service::prelogin::{ELEVATED_IPC_SUPPORTED, PRELOGIN_EXIT_ERROR};
        for version in ["1.3.9", "unknown"] {
            let err = require_ipc_support(version, || panic!("legacy service")).unwrap_err();
            assert_eq!(err, host::bridge::SERVICE_OUTDATED);
        }
        let old = || ElevationOutcome::Exited(PRELOGIN_EXIT_ERROR);
        let err = require_ipc_support("1.4.0", old).unwrap_err();
        assert_eq!(err, host::bridge::SERVICE_OUTDATED);
        assert!(host::bridge::refused_before_saving(&err));
        let err = require_ipc_support("1.4.0", || ElevationOutcome::Timeout).unwrap_err();
        assert_eq!(err, ELEVATION_FAILED);
        assert!(host::bridge::refused_before_saving(&err));
        require_ipc_support("1.4.0", || ElevationOutcome::Exited(ELEVATED_IPC_SUPPORTED)).unwrap();
    }

    #[test]
    fn elevated_ipc_never_mirrors_a_change_that_could_not_reach_the_helper() {
        use tailnet_desk_service::prelogin::PRELOGIN_EXIT_ERROR;
        for (outcome, expected) in [
            (
                ElevationOutcome::Exited(PRELOGIN_EXIT_ERROR),
                host::bridge::SERVICE_OUTDATED,
            ),
            (ElevationOutcome::Timeout, ELEVATION_FAILED),
            (ElevationOutcome::Failed, ELEVATION_FAILED),
        ] {
            let error = elevated_ipc_result(outcome, false, None).unwrap_err();
            assert_eq!(error, expected);
            assert!(host::bridge::refused_before_saving(&error));
        }
        for outcome in [
            ElevationOutcome::Exited(PRELOGIN_EXIT_ERROR),
            ElevationOutcome::Timeout,
        ] {
            let error = elevated_ipc_result(outcome, true, None).unwrap_err();
            assert!(!host::bridge::refused_before_saving(&error));
        }
    }

    #[test]
    fn elevated_ipc_needs_a_successful_exit_and_an_actual_reply() {
        use tailnet_desk_service::prelogin::{
            PRELOGIN_EXIT_INVALID_ARGS, SETTINGS_PROTECT_EXIT_UNCLEAR,
        };
        let answer = || Response::Ack {
            ok: true,
            detail: String::new(),
        };
        assert_eq!(
            elevated_ipc_result(ElevationOutcome::Exited(PRELOGIN_EXIT_OK), true, None)
                .unwrap_err(),
            ELEVATION_UNCLEAR
        );
        for (outcome, expected) in [
            (ElevationOutcome::UacCancelled, UAC_CANCELLED),
            (ElevationOutcome::Timeout, PRELOGIN_TIMEOUT_ERR),
            (
                ElevationOutcome::Exited(PRELOGIN_EXIT_SERVICE_UNAVAILABLE),
                ELEVATION_OFFLINE,
            ),
            (
                ElevationOutcome::Exited(SETTINGS_PROTECT_EXIT_UNCLEAR),
                ELEVATION_UNCLEAR,
            ),
            (
                ElevationOutcome::Exited(PRELOGIN_EXIT_INVALID_ARGS),
                host::bridge::SERVICE_OUTDATED,
            ),
        ] {
            assert_eq!(
                elevated_ipc_result(outcome, true, Some(answer())).unwrap_err(),
                expected
            );
        }
        assert!(matches!(
            elevated_ipc_result(
                ElevationOutcome::Exited(PRELOGIN_EXIT_OK),
                true,
                Some(answer())
            ),
            Ok(Response::Ack { ok: true, .. })
        ));
    }

    #[test]
    fn elevated_actions_use_only_fixed_compile_time_flags() {
        for (on, flag) in [(true, "on"), (false, "off")] {
            let action = ElevatedServiceAction::SetUacControl { on, state: 42 };
            assert_eq!(
                action.args_vec(),
                ["--set-host-option", "allowUacControl", flag, "42"]
            );
            assert_eq!(action.args_str(), action.args_vec().join(" "));
        }
        assert_eq!(
            ElevatedServiceAction::ConfigurePreLoginOn(None).args_str(),
            "--configure-prelogin on"
        );
        assert_eq!(
            ElevatedServiceAction::ConfigurePreLoginOn(None).args_vec(),
            vec!["--configure-prelogin", "on"]
        );
        let shown = ElevatedServiceAction::ConfigurePreLoginOn(Some(u64::MAX));
        assert_eq!(
            shown.args_str(),
            "--configure-prelogin on 18446744073709551615"
        );
        assert_eq!(shown.args_vec().join(" "), shown.args_str());
        assert_eq!(
            ElevatedServiceAction::ConfigurePreLoginOff.args_str(),
            "--configure-prelogin off"
        );
        assert_eq!(
            ElevatedServiceAction::ConfigurePreLoginOff.args_vec(),
            vec!["--configure-prelogin", "off"]
        );
        assert_eq!(
            ElevatedServiceAction::EnableTailscaleUnattended.args_str(),
            "--enable-tailscale-unattended"
        );
        assert_eq!(
            ElevatedServiceAction::EnableTailscaleUnattended.args_vec(),
            vec!["--enable-tailscale-unattended"]
        );
        assert_eq!(
            ElevatedServiceAction::ConfigureFirewallOn.args_str(),
            "--configure-firewall on"
        );
        assert_eq!(
            ElevatedServiceAction::ConfigureFirewallOn.args_vec(),
            vec!["--configure-firewall", "on"]
        );
        assert_eq!(
            ElevatedServiceAction::ConfigureFirewallOff(None).args_str(),
            "--configure-firewall off"
        );
        assert_eq!(
            ElevatedServiceAction::ConfigureFirewallOff(None).args_vec(),
            vec!["--configure-firewall", "off"]
        );
        let saved = Ipv4Addr::new(100, 64, 0, 9);
        assert_eq!(
            ElevatedServiceAction::ConfigureFirewallOff(Some(saved)).args_str(),
            "--configure-firewall off 100.64.0.9"
        );
        assert_eq!(
            ElevatedServiceAction::ConfigureFirewallOff(Some(saved)).args_vec(),
            vec!["--configure-firewall", "off", "100.64.0.9"]
        );
    }

    #[test]
    fn firewall_exit_code_mapping_emits_typed_td_codes() {
        assert!(map_firewall_exit_code(PRELOGIN_EXIT_OK).is_ok());
        assert!(map_firewall_exit_code(PRELOGIN_EXIT_NOT_ELEVATED)
            .unwrap_err()
            .starts_with("[td:firewall.unauthorized]"));
        assert!(map_firewall_exit_code(FIREWALL_EXIT_UNAUTHORIZED)
            .unwrap_err()
            .starts_with("[td:firewall.unauthorized]"));
        assert!(map_firewall_exit_code(PRELOGIN_EXIT_SERVICE_UNAVAILABLE)
            .unwrap_err()
            .starts_with("[td:service.unavailable]"));
        assert!(map_firewall_exit_code(FIREWALL_EXIT_FOREIGN_RULE)
            .unwrap_err()
            .starts_with("[td:firewall.foreignRule]"));
        assert!(map_firewall_exit_code(FIREWALL_EXIT_OWN_RULE_CHANGED)
            .unwrap_err()
            .starts_with("[td:firewall.ownRuleChanged]"));
        assert!(map_firewall_exit_code(FIREWALL_EXIT_TAILSCALE_OFFLINE)
            .unwrap_err()
            .starts_with("[td:firewall.tailscaleOffline]"));
        assert!(map_firewall_exit_code(FIREWALL_EXIT_TIMED_OUT)
            .unwrap_err()
            .starts_with("[td:firewall.timeout]"));
        assert!(map_firewall_exit_code(FIREWALL_EXIT_BUSY)
            .unwrap_err()
            .starts_with("[td:firewall.busy]"));
        assert!(map_firewall_exit_code(99)
            .unwrap_err()
            .starts_with("[td:firewall.failed]"));
        assert!(FIREWALL_TIMEOUT_ERR.starts_with("[td:firewall.timeout]"));
        assert!(FIREWALL_BUSY_ERR.starts_with("[td:firewall.busy]"));
    }

    #[test]
    fn a_helper_counts_as_ended_only_once_it_has_ended() {
        use windows::Win32::System::Threading::{
            OpenProcess, PROCESS_ACCESS_RIGHTS, PROCESS_QUERY_LIMITED_INFORMATION,
            PROCESS_SYNCHRONIZE,
        };
        // Runs until its input is closed.
        let helper = || {
            Command::new("cmd")
                .args(["/D", "/C", "set /p x="])
                .creation_flags(CREATE_NO_WINDOW.0)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap()
        };
        let open = |id: u32, access: PROCESS_ACCESS_RIGHTS| unsafe {
            // SAFETY: The new handle has one owner.
            OwnedHandle::from_raw_handle(OpenProcess(access, false, id).unwrap().0)
        };

        // One that hangs is ended. Its input stays open until then.
        let mut child = helper();
        let _input = child.stdin.take();
        let hung = OwnedHandle::from(child);
        assert!(wait_until_ended(&hung, 50));
        assert!(matches!(
            wait_for_process_exit(hung, Duration::from_secs(5)),
            ElevationOutcome::Exited(1)
        ));

        // This handle does not allow that, so only the real end counts.
        let mut child = helper();
        let watched = open(child.id(), PROCESS_SYNCHRONIZE);
        let (done, ended) = std::sync::mpsc::channel();
        thread::spawn(move || done.send(wait_until_ended(&watched, 0)));
        assert!(ended.recv_timeout(Duration::from_millis(300)).is_err());
        drop(child.stdin.take());
        assert!(ended.recv_timeout(Duration::from_secs(10)).unwrap());
        child.wait().unwrap();

        // This one cannot be waited for at all.
        let mut child = helper();
        let blind = open(child.id(), PROCESS_QUERY_LIMITED_INFORMATION);
        assert!(!wait_until_ended(&blind, 0));
        drop(child.stdin.take());
        child.wait().unwrap();
    }

    /// Nobody may start another change of the firewall while the last helper can still make one.
    #[test]
    fn a_helper_that_is_late_blocks_further_changes_until_it_has_ended() {
        // Runs until its input is closed.
        let mut child = Command::new("cmd")
            .args(["/D", "/C", "set /p x="])
            .creation_flags(CREATE_NO_WINDOW.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let input = child.stdin.take();
        assert!(!has_live_pending_firewall_helper());
        let (told, ended) = std::sync::mpsc::channel();
        track_timed_out_firewall_helper(OwnedHandle::from(child), move || {
            // The state is read again before anything else may change it.
            told.send(has_live_pending_firewall_helper()).unwrap();
        });
        assert!(ended.recv_timeout(Duration::from_millis(300)).is_err());
        assert!(has_live_pending_firewall_helper(), "it still runs");
        drop(input);
        assert_eq!(ended.recv_timeout(Duration::from_secs(10)), Ok(true));
        let end = Instant::now() + Duration::from_secs(10);
        while has_live_pending_firewall_helper() {
            assert!(Instant::now() < end, "blocked for good");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn exit_code_mapping_emits_typed_td_codes() {
        assert!(map_prelogin_exit_code(PRELOGIN_EXIT_OK).is_ok());
        assert!(map_prelogin_exit_code(PRELOGIN_EXIT_NOT_ELEVATED)
            .unwrap_err()
            .starts_with("[td:prelogin.notElevated]"));
        assert!(map_prelogin_exit_code(PRELOGIN_EXIT_SERVICE_UNAVAILABLE)
            .unwrap_err()
            .starts_with("[td:service.unavailable]"));
        assert!(map_prelogin_exit_code(PRELOGIN_EXIT_PIN_REQUIRED)
            .unwrap_err()
            .starts_with("[td:prelogin.pinRequired]"));
        assert!(map_prelogin_exit_code(PRELOGIN_EXIT_POLICY_BLOCKED)
            .unwrap_err()
            .starts_with("[td:prelogin.policyBlocked]"));
        assert!(map_prelogin_exit_code(PRELOGIN_EXIT_TAILSCALE_UNAVAILABLE)
            .unwrap_err()
            .starts_with("[td:prelogin.tailscaleUnavailable]"));
        assert_eq!(
            map_prelogin_exit_code(PRELOGIN_EXIT_STATE_CHANGED),
            Err(host::bridge::STATE_CHANGED.into())
        );
        assert!(map_prelogin_exit_code(PRELOGIN_EXIT_UNCLEAR)
            .unwrap_err()
            .starts_with("[td:prelogin.unclear]"));
        assert_eq!(
            map_prelogin_exit_code(24),
            Err(crate::settings_access::SETTINGS_AUTH_REQUIRED.into())
        );
        assert_eq!(
            map_prelogin_exit_code(25),
            Err(crate::settings_access::SETTINGS_PIN_REQUIRED.into())
        );
        assert_eq!(
            map_prelogin_exit_code(26),
            Err(host::security::TOTP_NOT_CONFIGURED.into())
        );
        assert_eq!(
            map_prelogin_exit_code(27),
            Err(crate::settings_access::SETTINGS_RECOVERY_REQUIRED.into())
        );
        assert_eq!(
            map_prelogin_exit_code(28),
            Err(crate::settings_access::SETTINGS_LOCKED.into())
        );
        assert_eq!(
            map_prelogin_exit_code(35),
            Err(host::bridge::FILE_IN_USE.into())
        );
        assert!(map_prelogin_exit_code(99)
            .unwrap_err()
            .starts_with("[td:prelogin.failed]"));
        assert!(PRELOGIN_TIMEOUT_ERR.starts_with("[td:prelogin.timeout]"));
    }

    #[test]
    fn an_unknown_settings_protection_failure_does_not_blame_a_remote_session() {
        use crate::settings_access as sa;
        for (outcome, error) in [
            (ElevationOutcome::Exited(1), sa::SETTINGS_FAILED),
            (ElevationOutcome::Failed, sa::SETTINGS_FAILED),
            (ElevationOutcome::Timeout, sa::SETTINGS_TIMEOUT),
            // What the service helper of this version can tell apart.
            (ElevationOutcome::Exited(24), sa::SETTINGS_AUTH_REQUIRED),
            (ElevationOutcome::Exited(25), sa::SETTINGS_PIN_REQUIRED),
            (
                ElevationOutcome::Exited(26),
                crate::host::security::TOTP_NOT_CONFIGURED,
            ),
            (ElevationOutcome::Exited(27), sa::SETTINGS_RECOVERY_REQUIRED),
            (ElevationOutcome::Exited(28), sa::SETTINGS_LOCKED),
            (ElevationOutcome::Exited(29), sa::SETTINGS_FAILED),
            (ElevationOutcome::Exited(30), sa::SETTINGS_TIMEOUT),
            (ElevationOutcome::Exited(34), PIN_WORKS_ERR),
            (
                ElevationOutcome::Exited(35),
                crate::host::bridge::FILE_IN_USE,
            ),
        ] {
            assert_eq!(settings_protection_result(outcome).unwrap_err(), error);
        }
        assert!(settings_protection_result(ElevationOutcome::Exited(PRELOGIN_EXIT_OK)).is_ok());
    }

    #[test]
    fn a_refused_option_says_why_and_an_unclear_one_never_counts_as_unchanged() {
        use crate::settings_access as sa;
        use host::bridge::{ADMIN_REQUIRED, STATE_CHANGED};
        const FAILED: &str = "[td:prelogin.failed] The option was not changed";
        for (outcome, error) in [
            (ElevationOutcome::Exited(36), host::bridge::SERVICE_OUTDATED),
            (ElevationOutcome::Exited(31), STATE_CHANGED),
            (ElevationOutcome::Exited(28), sa::SETTINGS_LOCKED),
            (ElevationOutcome::Exited(24), sa::SETTINGS_AUTH_REQUIRED),
            (ElevationOutcome::Exited(10), ADMIN_REQUIRED),
            (ElevationOutcome::Exited(30), OPTION_UNCLEAR),
            (ElevationOutcome::Timeout, OPTION_UNCLEAR),
            // Also what a service without this command answers.
            (ElevationOutcome::Exited(1), FAILED),
            (ElevationOutcome::Exited(15), FAILED),
            (ElevationOutcome::Failed, FAILED),
            (
                ElevationOutcome::UacCancelled,
                "[td:prelogin.uacCancelled] UAC elevation cancelled",
            ),
        ] {
            assert_eq!(option_result(outcome).unwrap_err(), error);
        }
        assert!(option_result(ElevationOutcome::Exited(0)).is_ok());
    }

    #[test]
    fn service_exe_verifier_rejects_relative_missing_directory_hardlink_and_junction() {
        let base = std::env::temp_dir().join(format!(
            "tnd-prelogin-verify-{:016x}",
            rand::random::<u64>()
        ));
        fs::create_dir_all(&base).unwrap();
        let file = base.join("tailnet-desk-svc.exe");
        fs::write(&file, b"stub").unwrap();

        // Valid absolute regular file (without elevated owner check for temp dir).
        let pinned = verify_service_exe_path(&file, false).unwrap();
        // While pinned with FILE_SHARE_READ only, concurrent write attempts are blocked (P2-8).
        assert!(OpenOptions::new().write(true).open(&file).is_err());
        drop(pinned);

        // Relative path rejected.
        assert!(verify_service_exe_path(Path::new("tailnet-desk-svc.exe"), false).is_err());

        // Missing path rejected.
        assert!(verify_service_exe_path(&base.join("missing.exe"), false).is_err());

        // Directory rejected.
        assert!(verify_service_exe_path(&base, false).is_err());

        // Multi-hardlink file rejected.
        let link = base.join("hardlink.exe");
        fs::hard_link(&file, &link).unwrap();
        assert!(verify_service_exe_path(&file, false).is_err());
        fs::remove_file(&link).unwrap();
        assert!(verify_service_exe_path(&file, false).is_ok());

        // Directory junction in ancestor chain rejected (mklink /J requires no elevation on Windows).
        let target_dir = base.join("real_dir");
        fs::create_dir_all(&target_dir).unwrap();
        let real_exe = target_dir.join("tailnet-desk-svc.exe");
        fs::write(&real_exe, b"stub").unwrap();
        let junction_dir = base.join("junction_dir");
        let status = Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &junction_dir.to_string_lossy(),
                &target_dir.to_string_lossy(),
            ])
            .creation_flags(CREATE_NO_WINDOW.0)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if status.is_ok_and(|s| s.success()) {
            let via_junction = junction_dir.join("tailnet-desk-svc.exe");
            let err = verify_service_exe_path(&via_junction, false).unwrap_err();
            assert!(err.starts_with("[td:prelogin.untrustedBinary]"));
            let _ = fs::remove_dir(&junction_dir);
        }

        let _ = fs::remove_dir_all(&base);
    }
}

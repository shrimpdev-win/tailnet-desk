use super::{
    build_pipe_sddl, caller, pipe_io, query_active_console_session_id, requests,
    PipeSecurityConfig, ServiceError,
};
use rand::{rngs::OsRng, RngCore};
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
    core::{w, HSTRING, PCWSTR},
    Win32::{
        Foundation::{
            LocalFree, BOOL, ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND,
            ERROR_PIPE_BUSY, HANDLE, HLOCAL,
        },
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SetSecurityInfo,
                SDDL_REVISION_1, SE_REGISTRY_KEY,
            },
            GetSecurityDescriptorDacl, ACL, PROTECTED_DACL_SECURITY_INFORMATION,
            PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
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
            Registry::{
                RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
                RegSetValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, KEY_SET_VALUE,
                KEY_WOW64_64KEY, REG_OPTION_NON_VOLATILE, REG_OPTION_VOLATILE, REG_SZ,
                REG_VALUE_TYPE,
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
const PRODUCTION_PIPE_PREFIX: &str = r"\\.\pipe\TailnetDeskSvcV1.";
const DYNAMIC_PIPE_NONCE_HEX_LEN: usize = 32;
const MAX_DYNAMIC_PIPE_ATTEMPTS: usize = 16;
const MAX_PUBLISHED_PIPE_REG_BYTES: u32 = 512;
const SERVICE_REG_PARENT_SUBKEY: PCWSTR = w!(r"SOFTWARE\TailnetDesk");
const SERVICE_REG_SUBKEY: PCWSTR = w!(r"SOFTWARE\TailnetDesk\Service");
const ACTIVE_PIPE_NAME_VALUE: PCWSTR = w!("ActivePipeName");
/// SYSTEM and Administrators have full registry control; Authenticated Users may only read.
const SERVICE_REG_SDDL: &str = "D:P(A;;KA;;;SY)(A;;KA;;;BA)(A;;KR;;;AU)";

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

/// Validates a CSPRNG dynamic production service pipe name (`\\.\pipe\TailnetDeskSvcV1.<32-lower-hex>`).
pub(crate) fn validate_production_pipe_name(name: &str) -> Result<(), ServiceError> {
    let valid = name
        .strip_prefix(PRODUCTION_PIPE_PREFIX)
        .is_some_and(|hex| {
            hex.len() == DYNAMIC_PIPE_NONCE_HEX_LEN
                && hex
                    .bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        });
    if valid {
        validate_name(name)
    } else {
        Err(ServiceError::AccessDenied(
            "invalid production service pipe name".into(),
        ))
    }
}

/// Case-insensitive match covering both the legacy fixed `PIPE_NAME` and any dynamic
/// `TailnetDeskSvcV1.<32-hex>` production pipe so casing tricks cannot skip `verify_service`
/// or `WRITE_DAC`.
fn is_production_pipe_name(name: &str) -> bool {
    if name.eq_ignore_ascii_case(PIPE_NAME) {
        return true;
    }
    if name.len() == PRODUCTION_PIPE_PREFIX.len() + DYNAMIC_PIPE_NONCE_HEX_LEN
        && name.is_char_boundary(PRODUCTION_PIPE_PREFIX.len())
    {
        let (prefix, suffix) = name.split_at(PRODUCTION_PIPE_PREFIX.len());
        return prefix.eq_ignore_ascii_case(PRODUCTION_PIPE_PREFIX)
            && suffix.bytes().all(|b| b.is_ascii_hexdigit());
    }
    false
}

fn generate_production_pipe_name() -> String {
    let mut bytes = [0u8; 16];
    OsRng.fill_bytes(&mut bytes);
    format!(
        "{PRODUCTION_PIPE_PREFIX}{:032x}",
        u128::from_be_bytes(bytes)
    )
}

fn decode_reg_sz_strict(units: &[u16]) -> Option<String> {
    let end = units.iter().position(|&c| c == 0).unwrap_or(units.len());
    // Reject trailing garbage after an interior NUL terminator.
    if units[end..].iter().any(|&c| c != 0) {
        return None;
    }
    String::from_utf16(&units[..end]).ok()
}

fn query_reg_sz(key: HKEY, value: PCWSTR) -> Result<Option<String>, ServiceError> {
    let mut ty = REG_VALUE_TYPE::default();
    let mut len = 0u32;
    // SAFETY: Probes value type and byte length on an open registry key handle.
    let probe = unsafe { RegQueryValueExW(key, value, None, Some(&mut ty), None, Some(&mut len)) };
    if matches!(probe, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) {
        return Ok(None);
    }
    if probe.is_err() {
        return Err(ServiceError::AccessDenied(format!(
            "cannot query published service pipe name ({})",
            probe.0
        )));
    }
    if ty != REG_SZ || len == 0 || len > MAX_PUBLISHED_PIPE_REG_BYTES || (len & 1) != 0 {
        return Err(ServiceError::AccessDenied(
            "invalid published service pipe name".into(),
        ));
    }
    let mut units = vec![0u16; (len as usize) / 2];
    let mut byte_len = len;
    // SAFETY: `units` owns `byte_len` writable bytes for `RegQueryValueExW`.
    let read = unsafe {
        RegQueryValueExW(
            key,
            value,
            None,
            Some(&mut ty),
            Some(units.as_mut_ptr().cast::<u8>()),
            Some(&mut byte_len),
        )
    };
    if matches!(read, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) {
        return Ok(None);
    }
    if read.is_err() {
        return Err(ServiceError::AccessDenied(format!(
            "cannot read published service pipe name ({})",
            read.0
        )));
    }
    if ty != REG_SZ || (byte_len & 1) != 0 {
        return Err(ServiceError::AccessDenied(
            "invalid published service pipe name".into(),
        ));
    }
    let valid_units = ((byte_len as usize) / 2).min(units.len());
    let text = decode_reg_sz_strict(&units[..valid_units])
        .ok_or_else(|| ServiceError::AccessDenied("invalid published service pipe name".into()))?;
    Ok(Some(text))
}

fn read_published_pipe_name() -> Result<Option<String>, ServiceError> {
    let mut key = HKEY::default();
    // SAFETY: Opens the 64-bit HKLM key read-only and closes it before returning.
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            SERVICE_REG_SUBKEY,
            0,
            KEY_QUERY_VALUE | KEY_WOW64_64KEY,
            &mut key,
        )
    };
    if matches!(status, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) {
        return Ok(None);
    }
    if status.is_err() {
        return Err(ServiceError::AccessDenied(format!(
            "cannot open service pipe registry key ({})",
            status.0
        )));
    }
    let res = query_reg_sz(key, ACTIVE_PIPE_NAME_VALUE);
    // SAFETY: Closes handle opened above.
    unsafe {
        let _ = RegCloseKey(key);
    }
    match res? {
        Some(name) => {
            validate_production_pipe_name(&name)?;
            Ok(Some(name))
        }
        None => Ok(None),
    }
}

fn publish_active_pipe_name(pipe_name: &str) -> Result<(), ServiceError> {
    validate_production_pipe_name(pipe_name)?;

    // Ensure `HKLM\SOFTWARE\TailnetDesk` is non-volatile so volatile `Service` and
    // non-volatile siblings (`InstallState`, `LastInstallDiag`) coexist cleanly.
    let mut parent = HKEY::default();
    // SAFETY: Static subkey; handle closed immediately if created/opened.
    let parent_status = unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            SERVICE_REG_PARENT_SUBKEY,
            0,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE | KEY_WOW64_64KEY,
            None,
            &mut parent,
            None,
        )
    };
    if parent_status.is_err() {
        return Err(ServiceError::Win32(format!(
            "cannot open TailnetDesk registry key ({})",
            parent_status.0
        )));
    }
    // SAFETY: Closes parent handle opened above.
    unsafe {
        let _ = RegCloseKey(parent);
    }

    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `sd` is allocated by SDDL conversion and always freed before returning.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            &HSTRING::from(SERVICE_REG_SDDL),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )?;
        let res = (|| -> Result<(), ServiceError> {
            let mut dacl: *mut ACL = std::ptr::null_mut();
            let mut present = BOOL::default();
            let mut defaulted = BOOL::default();
            GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted)?;
            if !present.as_bool() || dacl.is_null() {
                return Err(ServiceError::Win32("missing service registry DACL".into()));
            }
            let sa = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd.0,
                bInheritHandle: false.into(),
            };
            let mut key = HKEY::default();
            let create_status = RegCreateKeyExW(
                HKEY_LOCAL_MACHINE,
                SERVICE_REG_SUBKEY,
                0,
                None,
                REG_OPTION_VOLATILE,
                KEY_SET_VALUE
                    | KEY_WOW64_64KEY
                    | windows::Win32::System::Registry::REG_SAM_FLAGS(WRITE_DAC.0),
                Some(&sa),
                &mut key,
                None,
            );
            if create_status.is_err() {
                return Err(ServiceError::Win32(format!(
                    "cannot create service pipe registry key ({})",
                    create_status.0
                )));
            }
            let write_res = (|| -> Result<(), ServiceError> {
                // Enforce the protected DACL even if the subkey already existed.
                SetSecurityInfo(
                    HANDLE(key.0),
                    SE_REGISTRY_KEY,
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                    PSID::default(),
                    PSID::default(),
                    Some(dacl),
                    None,
                )
                .ok()?;
                let units: Vec<u16> = pipe_name.encode_utf16().chain([0]).collect();
                let bytes = std::slice::from_raw_parts(
                    units.as_ptr().cast::<u8>(),
                    units.len() * size_of::<u16>(),
                );
                let set_status =
                    RegSetValueExW(key, ACTIVE_PIPE_NAME_VALUE, 0, REG_SZ, Some(bytes));
                if set_status.is_err() {
                    return Err(ServiceError::Win32(format!(
                        "cannot publish active service pipe name ({})",
                        set_status.0
                    )));
                }
                Ok(())
            })();
            let _ = RegCloseKey(key);
            write_res
        })();
        let _ = LocalFree(HLOCAL(sd.0));
        res
    }
}

fn clear_published_pipe_name_if_matching(expected: &str) {
    let mut key = HKEY::default();
    // SAFETY: Best-effort cleanup on service shutdown; handle closed before return.
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            SERVICE_REG_SUBKEY,
            0,
            KEY_QUERY_VALUE | KEY_SET_VALUE | KEY_WOW64_64KEY,
            &mut key,
        )
    };
    if status.is_err() {
        return;
    }
    if matches!(query_reg_sz(key, ACTIVE_PIPE_NAME_VALUE), Ok(Some(current)) if current == expected)
    {
        // SAFETY: Deletes only our own published value while the handle is open.
        unsafe {
            let _ = RegDeleteValueW(key, ACTIVE_PIPE_NAME_VALUE);
        }
    }
    // SAFETY: Closes handle opened above.
    unsafe {
        let _ = RegCloseKey(key);
    }
}

fn resolve_client_target_with(
    requested_name: &str,
    is_system: bool,
    allow_custom_system_pipe: bool,
    read_published: impl FnOnce() -> Result<Option<String>, ServiceError>,
) -> Result<(String, bool), ServiceError> {
    validate_name(requested_name)?;
    if is_system && !requested_name.eq_ignore_ascii_case(PIPE_NAME) && !allow_custom_system_pipe {
        return Err(ServiceError::AccessDenied(
            "custom SYSTEM pipe forbidden".into(),
        ));
    }
    if requested_name.eq_ignore_ascii_case(PIPE_NAME) {
        if let Some(published) = read_published()? {
            validate_production_pipe_name(&published)?;
            return Ok((published, true));
        }
        return Ok((PIPE_NAME.to_owned(), true));
    }
    let verify_required = is_production_pipe_name(requested_name);
    Ok((requested_name.to_owned(), verify_required))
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
        let (target_name, verify_required) = resolve_client_target_with(
            &self.pipe_name,
            super::is_running_as_system(),
            cfg!(test),
            read_published_pipe_name,
        )?;

        let stop = AtomicBool::new(false);
        let mut options = OpenOptions::new();
        options
            .access_mode(super::CLIENT_ACCESS)
            .custom_flags(FILE_FLAG_OVERLAPPED.0)
            .security_qos_flags((SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION).0);
        let deadline = Instant::now() + TIMEOUT;
        let pipe = loop {
            match options.open(&target_name) {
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
        if verify_required {
            verify_service(handle(&pipe))?;
        }
        set_message_read_mode(&pipe)?;
        send(&pipe, &stop, req)?;
        Ok(pipe)
    }
}

struct PublishedPipeRegistration(Option<String>);

impl Drop for PublishedPipeRegistration {
    fn drop(&mut self) {
        if let Some(name) = self.0.take() {
            clear_published_pipe_name_if_matching(&name);
        }
    }
}

pub struct ServiceIpcServer {
    // Declared before `pipe` so Rust's declaration-order drop unpublishes the HKLM
    // registry value before the final server pipe handle closes.
    _published: PublishedPipeRegistration,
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
    if is_production_pipe_name(name) {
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
            _published: PublishedPipeRegistration(None),
            name,
            pipe,
            sddl,
            security,
            console: false,
            epoch: EPOCH.load(Ordering::Acquire),
            retry_sid: None,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn sddl(&self) -> &str {
        &self.sddl
    }

    fn create_dynamic_production_with(
        security: PipeSecurityConfig,
        mut next_candidate: impl FnMut() -> String,
        mut bind_first: impl FnMut(&str, &str) -> Result<File, ServiceError>,
    ) -> Result<Self, ServiceError> {
        let sddl = build_pipe_sddl(&security)?;
        let mut last_error = ServiceError::PipeSquatted;
        for _ in 0..MAX_DYNAMIC_PIPE_ATTEMPTS {
            let candidate = next_candidate();
            validate_production_pipe_name(&candidate)?;
            match bind_first(&candidate, &sddl) {
                Ok(pipe) => {
                    return Ok(Self {
                        _published: PublishedPipeRegistration(None),
                        name: candidate,
                        pipe,
                        sddl,
                        security,
                        console: false,
                        epoch: EPOCH.load(Ordering::Acquire),
                        retry_sid: None,
                    });
                }
                Err(ServiceError::PipeSquatted) => {
                    last_error = ServiceError::PipeSquatted;
                    continue;
                }
                Err(err) => return Err(err),
            }
        }
        Err(last_error)
    }

    pub fn console_server() -> Result<Self, ServiceError> {
        let epoch = EPOCH.load(Ordering::Acquire);
        let security = PipeSecurityConfig {
            allowed_user_sid: caller::active_user_sid(),
            ..Default::default()
        };
        let mut server = Self::create_dynamic_production_with(
            security,
            generate_production_pipe_name,
            |name, sddl| create(name, sddl, true),
        )?;
        // Publish ONLY AFTER the first pipe instance is created and owned by LocalSystem
        // so an unprivileged watcher reading HKLM can never race and squat the name.
        publish_active_pipe_name(&server.name)?;
        server.console = true;
        server._published = PublishedPipeRegistration(Some(server.name.clone()));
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
        _published: PublishedPipeRegistration(None),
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
        _published: PublishedPipeRegistration(None),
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

#[cfg(test)]
#[test]
fn validate_production_pipe_name_rejects_traversal_and_arbitrary_names() {
    let valid = generate_production_pipe_name();
    assert!(validate_production_pipe_name(&valid).is_ok());
    assert!(is_production_pipe_name(&valid));
    assert!(is_production_pipe_name(PIPE_NAME));
    assert!(is_production_pipe_name(&PIPE_NAME.to_ascii_lowercase()));
    let valid_upper_leaf = format!(
        r"\\.\pipe\{}",
        valid
            .strip_prefix(r"\\.\pipe\")
            .unwrap()
            .to_ascii_uppercase()
    );
    assert!(is_production_pipe_name(&valid_upper_leaf));

    let valid_fixed = format!("{PRODUCTION_PIPE_PREFIX}0123456789abcdef0123456789abcdef");
    assert!(validate_production_pipe_name(&valid_fixed).is_ok());

    for invalid in [
        PIPE_NAME,
        PRODUCTION_PIPE_PREFIX,
        r"\\.\pipe\TailnetDeskSvcV1.0123456789abcdef0123456789abcde", // 31 chars
        r"\\.\pipe\TailnetDeskSvcV1.0123456789abcdef0123456789abcdef0", // 33 chars
        r"\\.\pipe\TailnetDeskSvcV1.0123456789ABCDEF0123456789ABCDEF", // uppercase
        r"\\.\pipe\TailnetDeskSvcV1.0123456789abcdef0123456789abcdeg", // non-hex
        r"\\.\pipe\tailnetdesksvcv1.0123456789abcdef0123456789abcdef", // wrong prefix case
        r"\\.\pipe\TailnetDeskSvcV1\..\0123456789abcdef0123456789abcdef",
        r"\\.\pipe\..\TailnetDeskSvcV1.0123456789abcdef0123456789abcdef",
        r"\\server\pipe\TailnetDeskSvcV1.0123456789abcdef0123456789abcdef",
        r"\\.\pipe\TailnetDeskSvcV1.0123456789abcdef0123456789abcdef\sub",
        "\\\\.\\pipe\\TailnetDeskSvcV1.0123456789abcdef0123456789abcdef\0",
        r"\\.\pipe\OtherPipe",
        r"C:\TailnetDeskSvcV1.0123456789abcdef0123456789abcdef",
        "",
    ] {
        assert!(
            matches!(
                validate_production_pipe_name(invalid),
                Err(ServiceError::AccessDenied(_))
            ),
            "accepted invalid production pipe name: {invalid:?}"
        );
    }

    assert!(!is_production_pipe_name(r"\\.\pipe\TailnetDeskTest-123"));
    assert!(!is_production_pipe_name(r"\\.\pipe\TailnetDeskSvcV1.short"));
    assert!(!is_production_pipe_name(
        r"\\server\pipe\TailnetDeskSvcV1.0123456789abcdef0123456789abcdef"
    ));

    // Strict UTF-16 registry decoder rejects interior NUL smuggling.
    let valid_units: Vec<u16> = valid_fixed.encode_utf16().chain([0]).collect();
    assert_eq!(decode_reg_sz_strict(&valid_units), Some(valid_fixed));
    let smuggled: Vec<u16> = "ok\0evil".encode_utf16().chain([0]).collect();
    assert_eq!(decode_reg_sz_strict(&smuggled), None);
}

#[cfg(test)]
#[test]
fn dynamic_production_pipe_allocator_survives_squatted_fixed_and_colliding_names() {
    // Squat a colliding first candidate (and best-effort the legacy fixed name when unoccupied)
    // using an owner-only test pipe, then prove the dynamic allocator retries and succeeds with
    // a fresh CSPRNG name that supports in-place DACL updates (`WRITE_DAC`).
    let colliding = generate_production_pipe_name();
    let owner_sddl = "D:P(A;;GA;;;OW)";
    let _squatted_legacy = create(PIPE_NAME, owner_sddl, true).ok();
    let _squatted_candidate = create(&colliding, owner_sddl, true).unwrap();

    let mut attempts = 0usize;
    let colliding_clone = colliding.clone();
    let server = ServiceIpcServer::create_dynamic_production_with(
        PipeSecurityConfig::default(),
        move || {
            attempts += 1;
            if attempts == 1 {
                colliding_clone.clone()
            } else {
                generate_production_pipe_name()
            }
        },
        |name, _| create(name, owner_sddl, true),
    )
    .unwrap();

    assert_ne!(server.name(), PIPE_NAME);
    assert_ne!(server.name(), colliding);
    assert!(validate_production_pipe_name(server.name()).is_ok());

    // Verify `WRITE_DAC` was applied on the dynamic production pipe handle.
    let mut sd = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            &HSTRING::from(owner_sddl),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
        .unwrap();
        let res = SetKernelObjectSecurity(handle(&server.pipe), DACL_SECURITY_INFORMATION, sd);
        let _ = LocalFree(HLOCAL(sd.0));
        res.unwrap();
    }

    // Second FIRST_PIPE_INSTANCE creation on the allocated dynamic name is still rejected.
    assert!(matches!(
        create(server.name(), owner_sddl, true),
        Err(ServiceError::PipeSquatted)
    ));
}

#[cfg(test)]
#[test]
fn client_pipe_resolution_enforces_verification_and_system_policy() {
    let dynamic = generate_production_pipe_name();

    // 1. Default pipe resolves to validated published name and requires service verification.
    let (resolved, verify) =
        resolve_client_target_with(PIPE_NAME, false, false, || Ok(Some(dynamic.clone()))).unwrap();
    assert_eq!(resolved, dynamic);
    assert!(verify);

    // 2. SYSTEM caller using default pipe resolves published dynamic name with verification.
    let (resolved_sys, verify_sys) =
        resolve_client_target_with(PIPE_NAME, true, false, || Ok(Some(dynamic.clone()))).unwrap();
    assert_eq!(resolved_sys, dynamic);
    assert!(verify_sys);

    // 3. Absent published name falls back to PIPE_NAME and STILL enforces service verification.
    let (fallback, verify_fb) =
        resolve_client_target_with(PIPE_NAME, false, false, || Ok(None)).unwrap();
    assert_eq!(fallback, PIPE_NAME);
    assert!(verify_fb);

    // 4. Tampered/invalid published values fail closed (never fall back or connect).
    for tampered in [
        PIPE_NAME.to_owned(),
        r"\\.\pipe\AttackerPipe".to_owned(),
        r"\\attacker\pipe\TailnetDeskSvcV1.0123456789abcdef0123456789abcdef".to_owned(),
        r"\\.\pipe\TailnetDeskSvcV1.not-valid-hex".to_owned(),
    ] {
        assert!(matches!(
            resolve_client_target_with(PIPE_NAME, false, false, || Ok(Some(tampered.clone()))),
            Err(ServiceError::AccessDenied(_))
        ));
    }

    // 5. Direct connection to dynamic production pipe or mixed-case PIPE_NAME cannot bypass verify_service.
    let (direct_dyn, verify_dyn) =
        resolve_client_target_with(&dynamic, false, false, || Ok(None)).unwrap();
    assert_eq!(direct_dyn, dynamic);
    assert!(verify_dyn);

    let upper_leaf_dynamic = format!(
        r"\\.\pipe\{}",
        dynamic
            .strip_prefix(r"\\.\pipe\")
            .unwrap()
            .to_ascii_uppercase()
    );
    let (direct_upper, verify_upper) =
        resolve_client_target_with(&upper_leaf_dynamic, false, false, || Ok(None)).unwrap();
    assert_eq!(direct_upper, upper_leaf_dynamic);
    assert!(verify_upper);

    let (lower_fixed, verify_lower) =
        resolve_client_target_with(&PIPE_NAME.to_ascii_lowercase(), false, false, || {
            Ok(Some(dynamic.clone()))
        })
        .unwrap();
    assert_eq!(lower_fixed, dynamic);
    assert!(verify_lower);

    // 6. SYSTEM caller outside tests cannot connect to custom or explicit pipe names.
    for forbidden in [r"\\.\pipe\CustomTestPipe", dynamic.as_str()] {
        assert!(matches!(
            resolve_client_target_with(forbidden, true, false, || Ok(None)),
            Err(ServiceError::AccessDenied(_))
        ));
    }

    // 7. Non-SYSTEM caller on an unrelated test pipe does not require SCM verification.
    let (test_pipe, verify_test) =
        resolve_client_target_with(r"\\.\pipe\TailnetDeskTest-Unit", false, false, || Ok(None))
            .unwrap();
    assert_eq!(test_pipe, r"\\.\pipe\TailnetDeskTest-Unit");
    assert!(!verify_test);
}

#[cfg(test)]
#[test]
fn service_registry_sddl_is_protected_admin_system_write_and_au_read() {
    assert_eq!(SERVICE_REG_SDDL, "D:P(A;;KA;;;SY)(A;;KA;;;BA)(A;;KR;;;AU)");
    let mut sd = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            &HSTRING::from(SERVICE_REG_SDDL),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
        .unwrap();
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut present = BOOL::default();
        let mut defaulted = BOOL::default();
        GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted).unwrap();
        assert!(present.as_bool() && !dacl.is_null());
        let _ = LocalFree(HLOCAL(sd.0));
    }
}

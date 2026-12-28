use crate::state::{Scope, UiPreferencesDto, R};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    io::{self, ErrorKind, Read, Write},
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, OnceLock},
    time::{Duration, Instant},
};
use tailnet_desk_tailnet::{CliTailscaleClient, TailscaleClient, TlsIdentity, VerifiedPeer};
use tauri::{AppHandle, Emitter, Manager, WebviewWindow};
use windows::{
    core::{HSTRING, PCWSTR},
    Win32::{
        Foundation::{
            LocalFree, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS,
            ERROR_FILE_NOT_FOUND, ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION, HLOCAL, HWND,
        },
        Security::Cryptography::{
            CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
        },
        Storage::FileSystem::{
            MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MOVE_FILE_FLAGS,
        },
        UI::WindowsAndMessaging::{
            MessageBoxW, IDYES, MB_DEFBUTTON2, MB_ICONWARNING, MB_SETFOREGROUND, MB_TOPMOST,
            MB_YESNO,
        },
    },
};
use zeroize::{Zeroize, Zeroizing};

pub fn directory(app: &AppHandle) -> R<PathBuf> {
    let dir = app.path().app_local_data_dir().map_err(|e| e.to_string())?;
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

pub(crate) fn save(path: &Path, bytes: &[u8]) -> R<()> {
    write_beside(path, bytes, |new| {
        replace(new, path).map_err(|e| e.to_string())
    })
}

/// Saves only while the file still holds what the caller has `read` from it, `None` for no
/// file. Otherwise the file stays and this returns false. That is checked before every try,
/// because another program that kept the file busy may have changed it.
pub(crate) fn save_over(path: &Path, read: Option<&[u8]>, bytes: &[u8], limit: usize) -> R<bool> {
    // Never install settings this app would refuse to read on the next run.
    if bytes.len() > limit {
        return Err(ErrorKind::FileTooLarge.to_string());
    }
    write_beside(path, bytes, |new| {
        let Some(read) = read else {
            // Another window can create the first file even after the last check.
            return move_new(new, path).map_err(|e| settings_file_error(path, e));
        };
        let mut same = false;
        while_busy(|| {
            same = same_record(path, read, limit)?;
            if same {
                move_over(new, path)
            } else {
                Ok(())
            }
        })
        .map_err(|e| settings_file_error(path, e))?;
        Ok(same)
    })
}

fn held(error: &windows::core::Error) -> bool {
    error.code() == ERROR_SHARING_VIOLATION.to_hresult()
        || error.code() == ERROR_LOCK_VIOLATION.to_hresult()
}

pub(crate) fn settings_file_error(path: &Path, error: windows::core::Error) -> String {
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;

    // A failed replacement can also mean missing permissions. Only report a
    // lock if Windows confirms a sharing conflict, not for every access denial.
    if held(&error)
        || (error.code() == ERROR_ACCESS_DENIED.to_hresult()
            && fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
                .open(path)
                .is_err_and(|e| held(&e.into())))
    {
        return crate::host::bridge::FILE_IN_USE.into();
    }
    error.to_string()
}

fn if_present<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        other => other.map(Some),
    }
}

/// Only local settings use these limits. The size comes from the same handle
/// as the bytes; a writer may still append after the size check.
fn open_record(path: &Path, limit: usize) -> io::Result<Option<(io::Take<fs::File>, usize)>> {
    let Some(file) = if_present(fs::File::open(path))? else {
        return Ok(None);
    };
    let length = file.metadata()?.len();
    if length > limit as u64 {
        return Err(ErrorKind::FileTooLarge.into());
    }
    Ok(Some((file.take(limit as u64 + 1), length as usize)))
}

/// `None` if there is no file. Never hand a truncated prefix to JSON repair.
pub(crate) fn content(path: &Path, limit: usize) -> io::Result<Option<Vec<u8>>> {
    let Some((input, length)) = open_record(path, limit)? else {
        return Ok(None);
    };
    read_record(input, length, limit).map(Some)
}

fn read_record(mut input: impl Read, length: usize, limit: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(length)
        .map_err(|_| ErrorKind::OutOfMemory)?;
    input.by_ref().take(length as u64).read_to_end(&mut bytes)?;
    // Normally this is just the EOF probe. On growth avoid doubling a nearly
    // full buffer beyond the limit, even for a file that never stops growing.
    let mut extra = [0; 8192];
    loop {
        let n = match input.read(&mut extra) {
            Ok(0) => return Ok(bytes),
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if n > limit - bytes.len() {
            return Err(ErrorKind::FileTooLarge.into());
        }
        if n > bytes.capacity() - bytes.len() {
            let next = (bytes.len() * 2).max(bytes.len() + n).min(limit);
            bytes
                .try_reserve_exact(next - bytes.len())
                .map_err(|_| ErrorKind::OutOfMemory)?;
        }
        bytes.extend_from_slice(&extra[..n]);
    }
}

// Avoid another full copy of every peer's icons during the optimistic check.
fn same_record(path: &Path, mut remaining: &[u8], limit: usize) -> io::Result<bool> {
    let Some((mut input, length)) = open_record(path, limit)? else {
        return Ok(false);
    };
    if remaining.len() != length {
        return Ok(false);
    }
    let mut buf = [0; 8192];
    loop {
        let n = match input.read(&mut buf) {
            Ok(0) => return Ok(remaining.is_empty()),
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        let Some(rest) = remaining.strip_prefix(&buf[..n]) else {
            return Ok(false);
        };
        remaining = rest;
    }
}

/// `place` gets a finished file in the same directory. What it leaves there is removed.
fn write_beside<T>(path: &Path, bytes: &[u8], place: impl FnOnce(&Path) -> R<T>) -> R<T> {
    let tmp = path.with_extension(format!("{}.tmp", rand::random::<u128>()));
    let mut file = fs::File::create_new(&tmp).map_err(|e| e.to_string())?;
    let write = file.write_all(bytes).and_then(|_| file.sync_all());
    drop(file);
    if let Err(e) = write {
        let _ = fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    let result = place(&tmp);
    let _ = fs::remove_file(tmp);
    result
}

/// Moves a finished file over `to` in the same directory.
pub(crate) fn replace(from: &Path, to: &Path) -> windows::core::Result<()> {
    while_busy(|| move_over(from, to))
}

fn move_over(from: &Path, to: &Path) -> windows::core::Result<()> {
    move_file(from, to, MOVEFILE_REPLACE_EXISTING)
}

/// Moves a file only to a place where there is none at that moment. Returns false if there
/// is one, or if the file itself is gone. Then nothing was changed.
fn move_new(from: &Path, to: &Path) -> windows::core::Result<bool> {
    #[cfg(test)]
    refused::moving();
    match while_busy(|| move_file(from, to, MOVE_FILE_FLAGS(0))) {
        Err(e)
            if [
                ERROR_ALREADY_EXISTS,
                ERROR_FILE_EXISTS,
                ERROR_FILE_NOT_FOUND,
            ]
            .iter()
            .any(|meanwhile| e.code() == meanwhile.to_hresult()) =>
        {
            Ok(false)
        }
        result => result.map(|()| true),
    }
}

fn move_file(from: &Path, to: &Path, how: MOVE_FILE_FLAGS) -> windows::core::Result<()> {
    let (from, to) = (
        HSTRING::from(from.as_os_str()),
        HSTRING::from(to.as_os_str()),
    );
    // SAFETY: Both strings are NUL-terminated and outlive the call.
    unsafe { MoveFileExW(&from, &to, how | MOVEFILE_WRITE_THROUGH) }
}

const BUSY_TRIES: u32 = 11;
const BUSY_RETRY: Duration = Duration::from_millis(30);

/// Repeats a step for up to 300 ms while Windows refuses it because another
/// program has the file or the folder open. Every other error is final.
pub(crate) fn while_busy(
    mut step: impl FnMut() -> windows::core::Result<()>,
) -> windows::core::Result<()> {
    for _ in 1..BUSY_TRIES {
        match step() {
            Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() || held(&e) => {
                #[cfg(test)]
                refused::report();
                std::thread::sleep(BUSY_RETRY);
            }
            result => return result,
        }
    }
    step()
}

/// Lets a test close its handle after the first refusal, whatever the timing.
#[cfg(test)]
pub(crate) mod refused {
    use std::cell::RefCell;

    thread_local! {
        static NEXT: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
        static MOVE: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
    }

    /// Runs it right before a file is moved to a place that was found empty.
    pub(super) fn before_move(run: impl FnOnce() + 'static) {
        MOVE.set(Some(Box::new(run)));
    }

    pub(super) fn moving() {
        if let Some(run) = MOVE.take() {
            run();
        }
    }

    pub(crate) fn then(run: impl FnOnce() + 'static) {
        NEXT.set(Some(Box::new(run)));
    }

    pub(crate) fn is_waiting() -> bool {
        NEXT.with_borrow(Option::is_some)
    }

    pub(super) fn report() {
        if let Some(run) = NEXT.take() {
            run();
        }
    }
}

pub fn preferences(dir: &Path) -> UiPreferencesDto {
    crate::preferences::load(dir)
}
pub fn save_prefs(dir: &Path, prefs: &UiPreferencesDto) -> R<()> {
    crate::preferences::store(dir, prefs)
}

const FIREWALL_IP: &str = "firewall-ip.txt";

/// The address of the firewall rule that was last seen as ours. While Tailscale is off, a
/// rule for a renamed adapter can be recognized only by it.
pub(crate) fn firewall_ip(dir: &Path) -> Option<Ipv4Addr> {
    let text = fs::read_to_string(dir.join(FIREWALL_IP)).ok()?;
    let ip = text.trim().parse().ok()?;
    tailnet_desk_tailnet::is_tailscale_ipv4(ip).then_some(ip)
}

pub(crate) fn remember_firewall_ip(dir: &Path, ip: Option<Ipv4Addr>) {
    if firewall_ip(dir) == ip {
        return;
    }
    let path = dir.join(FIREWALL_IP);
    let done = match ip {
        Some(ip) => save(&path, ip.to_string().as_bytes()),
        None => fs::remove_file(&path).map_err(|e| e.to_string()),
    };
    if let Err(error) = done {
        tracing::warn!(%error, "the address of the firewall rule was not kept");
    }
}

// User-scoped DPAPI. Never export a service key to the UI.
pub(crate) fn protect(input: &mut [u8], encrypt: bool) -> R<Zeroizing<Vec<u8>>> {
    let blob = CRYPT_INTEGER_BLOB {
        cbData: input.len().try_into().map_err(|_| "Invalid key size")?,
        pbData: input.as_mut_ptr(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: DPAPI borrows the input and returns a LocalAlloc-owned buffer.
    unsafe {
        if encrypt {
            CryptProtectData(
                &blob,
                PCWSTR::null(),
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        } else {
            CryptUnprotectData(
                &blob,
                None,
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        }
        .map_err(|_| "Unable to protect host identity")?;
        if output.pbData.is_null() {
            return Err("Empty DPAPI result".into());
        }
        let data = std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
        let copied = Zeroizing::new(data.to_vec());
        data.zeroize();
        let _ = LocalFree(HLOCAL(output.pbData.cast()));
        Ok(copied)
    }
}

pub(crate) fn key(network: &str, node: &str) -> String {
    format!("{:x}", Sha256::digest(format!("{network}\0{node}")))
}

pub(crate) fn known_peer_key(peer_id: &str) -> R<String> {
    let status = CliTailscaleClient::new()
        .status()
        .map_err(|e| e.to_string())?;
    if peer_id.is_empty() || !status.running || !status.peers.iter().any(|p| p.peer_id == peer_id) {
        return Err("Unknown peer in current tailnet".into());
    }
    let network = status
        .tailnet_name
        .filter(|s| !s.is_empty())
        .ok_or("Missing tailnet")?;
    Ok(key(&network, peer_id))
}

/// Another program, such as a backup, can put a file there at any moment.
const IDENTITY_LOOKS: u32 = 5;

/// Creates it if there is none. What is at its place is used and never replaced.
pub fn identity(dir: &Path, scope: &Scope) -> R<TlsIdentity> {
    let identity_path =
        |node: &str| dir.join(format!("identity-{}.bin", key(&scope.network, node)));
    let legacy = identity_path(&scope.ip.to_string());
    let path = scope
        .self_peer_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .map(identity_path)
        .unwrap_or_else(|| legacy.clone());
    let stored = |path: &Path| if_present(fs::read(path)).map_err(|e| e.to_string());
    for _ in 0..IDENTITY_LOOKS {
        if let Some(saved) = stored(&path)? {
            return open_identity(saved);
        }
        if let Some(saved) = stored(&legacy)? {
            // One that cannot be used stays where it is.
            open_identity(saved)?;
            // Move only the original DPAPI ciphertext. Never reuse a migrated IP for a new node.
            // The next look reads what is there now, whoever put it there.
            move_new(&legacy, &path).map_err(|e| e.to_string())?;
            continue;
        }
        let (value, sealed) = new_identity(scope)?;
        let installed = write_beside(&path, &sealed, |new| {
            move_new(new, &path).map_err(|e| e.to_string())
        })?;
        if installed {
            return Ok(value);
        }
    }
    Err("The host identity keeps changing".into())
}

fn open_identity(mut stored: Vec<u8>) -> R<TlsIdentity> {
    let data = protect(&mut stored, false)?;
    let (cert_der, key_der): (Vec<u8>, Vec<u8>) =
        serde_json::from_slice(&data).map_err(|_| "Invalid host identity")?;
    let fingerprint_sha256 = format!("{:x}", Sha256::digest(&cert_der));
    Ok(TlsIdentity {
        cert_der,
        key_der,
        fingerprint_sha256,
    })
}

/// A new one, and what to keep of it in the file.
fn new_identity(scope: &Scope) -> R<(TlsIdentity, Zeroizing<Vec<u8>>)> {
    let value =
        TlsIdentity::generate_self_signed(&scope.name, scope.ip).map_err(|e| e.to_string())?;
    let mut data = Zeroizing::new(
        serde_json::to_vec(&(&value.cert_der, &value.key_der))
            .map_err(|_| "Identity serialization failed")?,
    );
    let sealed = protect(&mut data, true)?;
    Ok((value, sealed))
}

// Discovery deliberately rejects every certificate. No application data can
// leave this probe. The subsequent connection uses the pinned TLS 1.3 verifier.
#[allow(deprecated)] // The workspace explicitly selects the ring provider.
fn provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}
#[derive(Debug, Default)]
struct Probe(OnceLock<String>);
use rustls::{
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    pki_types::{CertificateDer, ServerName, UnixTime},
    DigitallySignedStruct, Error, SignatureScheme,
};
impl ServerCertVerifier for Probe {
    fn verify_server_cert(
        &self,
        cert: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let _ = self.0.set(format!("{:x}", Sha256::digest(cert.as_ref())));
        Err(Error::General("Fingerprint discovery only".into()))
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(Error::General("TLS 1.2 disabled".into()))
    }
    fn verify_tls13_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        sig: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        rustls::crypto::verify_tls13_signature(
            msg,
            cert,
            sig,
            &provider().signature_verification_algorithms,
        )
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

pub fn pin_path(dir: &Path, peer: &VerifiedPeer) -> PathBuf {
    dir.join(format!(
        "peer-{}.sha256",
        key(&peer.tailnet_name, &peer.peer_id)
    ))
}

/// Only an explicit first-contact approval may create a previously absent pin.
pub(crate) fn fingerprint(
    app: &AppHandle,
    path: &Path,
    addr: SocketAddr,
    peer: &VerifiedPeer,
    owner: isize,
    lang: crate::text::Lang,
) -> R<(String, bool)> {
    if path.try_exists().map_err(|e| e.to_string())? {
        let saved = fs::read_to_string(path).map_err(|e| e.to_string())?;
        return Ok((normalized_fingerprint(&saved)?, false));
    }
    // The blocking task may have been queued while the policy changed.
    crate::device_access::require_peer_tags(app, peer)?;
    let fp = probe_fingerprint(addr)?;
    // A slow probe must not open a confirmation prompt for a now-hidden PC.
    if crate::device_access::peer_tag_policy(app)?.is_restricted() {
        check_fingerprint_peer(app, peer)?;
    }
    let text = HSTRING::from(crate::text::confirm_fingerprint(lang, addr, &fp));
    let title = format!("TailnetDesk · {}", lang.pick(crate::text::HOST_CHECK));
    // SAFETY: The modal prompt borrows valid UTF-16 strings until return.
    let choice = unsafe {
        MessageBoxW(
            HWND(owner as *mut _),
            &text,
            &HSTRING::from(title),
            MB_YESNO | MB_DEFBUTTON2 | MB_ICONWARNING | MB_SETFOREGROUND | MB_TOPMOST,
        )
    };
    if choice != IDYES {
        return Err("Fingerprint confirmation cancelled".into());
    }
    Ok((fp, true))
}

fn probe_fingerprint(addr: SocketAddr) -> R<String> {
    tailnet_desk_tailnet::validate_bind_addr(addr).map_err(|e| e.to_string())?;
    let probe = Arc::new(Probe::default());
    let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| e.to_string())?
        .dangerous()
        .with_custom_certificate_verifier(probe.clone())
        .with_no_client_auth();
    let mut conn =
        rustls::ClientConnection::new(Arc::new(cfg), ServerName::IpAddress(addr.ip().into()))
            .map_err(|e| e.to_string())?;
    let timeout = Duration::from_secs(5);
    let mut tcp =
        std::net::TcpStream::connect_timeout(&addr, timeout).map_err(|e| e.to_string())?;
    let local = tcp.local_addr().map_err(|e| e.to_string())?;
    tailnet_desk_tailnet::validate_bind_addr(local).map_err(|e| e.to_string())?;
    let SocketAddr::V4(local) = local else {
        return Err("Local Tailscale IPv4 address required".into());
    };
    tailnet_desk_tailnet::CliTailscaleClient::new()
        .validate_local_ip(*local.ip())
        .map_err(|e| e.to_string())?;
    tcp.set_read_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    tcp.set_write_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    let _ = conn.complete_io(&mut tcp);
    drop(tcp);
    probe
        .0
        .get()
        .cloned()
        .ok_or_else(|| "Host fingerprint unavailable".into())
}

pub fn remember(path: &Path, fp: &str, first_contact: bool) -> R<()> {
    let fp = normalized_fingerprint(fp)?;
    let mut changes = PIN_CHANGES
        .lock()
        .map_err(|_| "Fingerprint store unavailable")?;
    if path.try_exists().map_err(|e| e.to_string())? {
        if !fs::read_to_string(path)
            .map_err(|e| e.to_string())?
            .eq_ignore_ascii_case(&fp)
        {
            return Err("[td:tofu.mismatch] Host fingerprint changed".into());
        }
    } else if first_contact {
        save(path, fp.as_bytes())?;
    } else {
        return Err("Host fingerprint was revoked. Reconnect to confirm it again.".into());
    }
    changes.remove(path);
    Ok(())
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct TofuMismatchDto {
    peer_id: String,
    peer_name: String,
    peer_ip: String,
    expected_fingerprint: String,
    actual_fingerprint: String,
}

struct PendingChange {
    peer: VerifiedPeer,
    expected: String,
    actual: String,
    deadline: Instant,
}

static PIN_CHANGES: LazyLock<Mutex<HashMap<PathBuf, Arc<PendingChange>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn normalized_fingerprint(raw: &str) -> R<String> {
    if raw.len() != 64 || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Expected a 32-byte SHA-256 fingerprint in hex".into());
    }
    Ok(raw.to_ascii_lowercase())
}

fn check_fingerprint_peer(app: &AppHandle, prior: &VerifiedPeer) -> R<()> {
    let current = CliTailscaleClient::new()
        .verify_peer(prior.tailscale_ip)
        .map_err(|_| "Unverified peer")?;
    crate::transport::verify_binding(prior, &current)?;
    crate::device_access::require_peer_tags(app, &current)
}

pub fn report_mismatch(
    app: &AppHandle,
    path: &Path,
    addr: SocketAddr,
    peer: &VerifiedPeer,
    expected: &str,
) -> R<bool> {
    if addr.ip() != peer.tailscale_ip || !path.try_exists().map_err(|e| e.to_string())? {
        return Ok(false);
    }
    // This may run independently after a failed TLS attempt. Authorize the
    // extra probe itself, then check again before revealing the new pin.
    check_fingerprint_peer(app, peer)?;
    let actual = probe_fingerprint(addr)?;
    if actual.eq_ignore_ascii_case(expected) {
        return Ok(false);
    }
    check_fingerprint_peer(app, peer)?;
    {
        let mut changes = PIN_CHANGES
            .lock()
            .map_err(|_| "Fingerprint store unavailable")?;
        let saved = fs::read_to_string(path).map_err(|e| e.to_string())?;
        if !saved.eq_ignore_ascii_case(expected) {
            return Err("[td:tofu.mismatch] Saved fingerprint changed during verification".into());
        }
        let now = Instant::now();
        changes.retain(|_, change| change.deadline > now);
        changes.insert(
            path.to_owned(),
            Arc::new(PendingChange {
                peer: peer.clone(),
                expected: saved,
                actual: actual.clone(),
                deadline: now + Duration::from_secs(120),
            }),
        );
    }
    app.emit_to(
        "main",
        "tailnet://tofu-mismatch",
        TofuMismatchDto {
            peer_id: peer.peer_id.clone(),
            peer_name: peer.host_name.clone(),
            peer_ip: peer.tailscale_ip.to_string(),
            expected_fingerprint: expected.to_owned(),
            actual_fingerprint: actual,
        },
    )
    .map_err(|e| e.to_string())?;
    Ok(true)
}

fn launcher_pin_path(app: &AppHandle, window: &WebviewWindow, peer_id: &str) -> R<PathBuf> {
    crate::commands::main_only(window)?;
    let peer = known_peer_key(peer_id)?;
    Ok(directory(app)?.join(format!("peer-{peer}.sha256")))
}

fn trust(
    dir: &Path,
    peer_id: &str,
    raw: &str,
    authorize: impl FnOnce(&VerifiedPeer) -> R<()>,
) -> R<bool> {
    let fp = normalized_fingerprint(raw)?;
    let change = {
        let changes = PIN_CHANGES
            .lock()
            .map_err(|_| "Fingerprint store unavailable")?;
        let now = Instant::now();
        let mut pending = changes
            .values()
            .filter(|c| c.peer.peer_id == peer_id && c.actual == fp && c.deadline > now);
        let change = pending.next().ok_or("No pending fingerprint change")?;
        if pending.next().is_some() {
            return Err("Fingerprint changed or expired. Reconnect to verify again.".into());
        }
        Arc::clone(change)
    };
    // The dialog can outlive tag membership. Refresh the challenged identity
    // without holding the lock across a CLI call, then commit only that challenge.
    authorize(&change.peer)?;
    let path = pin_path(dir, &change.peer);
    let mut changes = PIN_CHANGES
        .lock()
        .map_err(|_| "Fingerprint store unavailable")?;
    if change.deadline <= Instant::now()
        || !changes.get(&path).is_some_and(|c| Arc::ptr_eq(c, &change))
        || fs::read_to_string(&path).map_err(|e| e.to_string())? != change.expected
    {
        return Err("Fingerprint changed or expired. Reconnect to verify again.".into());
    }
    crate::device_access::remove_for_pin(&path)?;
    save(&path, fp.as_bytes())?;
    changes.remove(&path);
    Ok(true)
}

fn revoke(path: &Path) -> R<bool> {
    let mut changes = PIN_CHANGES
        .lock()
        .map_err(|_| "Fingerprint store unavailable")?;
    changes.remove(path);
    crate::device_access::remove_for_pin(path)?;
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.to_string()),
    }
}

#[tauri::command]
pub async fn trust_peer_fingerprint(
    app: AppHandle,
    window: WebviewWindow,
    peer_id: String,
    fingerprint_sha256: String,
) -> R<bool> {
    crate::commands::main_only(&window)?;
    crate::transport::blocking(move || {
        trust(&directory(&app)?, &peer_id, &fingerprint_sha256, |peer| {
            check_fingerprint_peer(&app, peer)
        })
    })
    .await
}

#[tauri::command]
pub async fn revoke_peer_fingerprint(
    app: AppHandle,
    window: WebviewWindow,
    peer_id: String,
) -> R<bool> {
    crate::transport::blocking(move || revoke(&launcher_pin_path(&app, &window, &peer_id)?)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prefs_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tnd-{name}-{}", rand::random::<u128>()));
        fs::create_dir(&dir).unwrap();
        dir
    }

    fn named(alias: &str) -> UiPreferencesDto {
        let mut prefs = UiPreferencesDto {
            theme: "dark".into(),
            locked_peer_ids: vec!["locked".into()],
            ..UiPreferencesDto::default()
        };
        prefs.peer_aliases.insert("pc1".into(), alias.into());
        prefs
            .peer_connect_presets
            .insert("pc1".into(), "split".into());
        prefs
    }

    fn backups(dir: &Path) -> Vec<PathBuf> {
        fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("preferences.damaged-")
            })
            .collect()
    }

    #[test]
    fn local_record_limits_cover_growth_and_never_install_unreadable_output() {
        let dir = prefs_dir("record-limit");
        let path = dir.join("record.json");
        let limit = 8;
        fs::write(&path, b"123").unwrap();
        let (input, length) = open_record(&path, limit).unwrap().unwrap();
        fs::write(&path, b"12345678").unwrap();
        assert_eq!(read_record(input, length, limit).unwrap(), b"12345678");
        assert!(save_over(&path, Some(b"12345678"), b"123456789", limit).is_err());
        assert_eq!(content(&path, limit).unwrap().unwrap(), b"12345678");

        let (mut input, length) = open_record(&path, limit).unwrap().unwrap();
        fs::write(&path, b"123456789-more").unwrap();
        assert_eq!(
            read_record(&mut input, length, limit).unwrap_err().kind(),
            ErrorKind::FileTooLarge
        );
        assert_eq!(input.limit(), 0);
        drop(input);
        assert_eq!(
            content(&path, limit).unwrap_err().kind(),
            ErrorKind::FileTooLarge
        );
        assert!(save_over(&path, Some(b"12345678"), b"x", limit).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"123456789-more");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn oversized_preferences_are_not_repaired_or_replaced_before_a_real_reload() {
        use crate::preferences::{notice, reload_unread, Notice, MAX_BYTES};
        let dir = prefs_dir("large-prefs");
        let path = dir.join("preferences.json");
        let oversized = || {
            fs::File::create(&path)
                .unwrap()
                .set_len(MAX_BYTES as u64 + 1)
                .unwrap();
        };
        oversized();
        assert!(preferences(&dir) == UiPreferencesDto::default());
        assert_eq!(notice(&dir), Some(Notice::Unreadable));
        assert!(save_prefs(&dir, &named("Lost")).is_err());
        assert!(backups(&dir).is_empty());
        assert_eq!(fs::metadata(&path).unwrap().len(), MAX_BYTES as u64 + 1);

        fs::write(&path, serde_json::to_vec(&named("Restored")).unwrap()).unwrap();
        assert!(save_prefs(&dir, &named("Stale")).is_err());
        assert!(reload_unread(&dir).unwrap() == named("Restored"));
        assert_eq!(notice(&dir), None);
        save_prefs(&dir, &named("Mine")).unwrap();

        // A previous good read must not be used as a fallback for this edit.
        oversized();
        assert!(save_prefs(&dir, &named("Stale")).is_err());
        assert_eq!(notice(&dir), Some(Notice::Unreadable));
        assert_eq!(fs::metadata(&path).unwrap().len(), MAX_BYTES as u64 + 1);
        fs::write(&path, serde_json::to_vec(&named("Theirs")).unwrap()).unwrap();
        assert!(reload_unread(&dir).unwrap() == named("Theirs"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn one_bad_value_keeps_every_other_preference() {
        let dir = prefs_dir("salvage");
        let path = dir.join("preferences.json");
        let mut saved = serde_json::to_value(named("Office")).unwrap();
        saved["theme"] = "neon".into();
        saved["closeToTray"] = "yes".into();
        saved["peerAliases"]["pc2"] = "x".repeat(49).into();
        saved["peerConnectPresets"]["pc2"] = "unknown".into();
        saved["lockedPeerIds"] = serde_json::json!(["locked", 7]);
        let original = serde_json::to_vec(&saved).unwrap();
        fs::write(&path, &original).unwrap();

        let loaded = preferences(&dir);
        let mut expected = named("Office");
        expected.theme = "system".into();
        assert!(loaded == expected);
        // The original stays available, and the repaired file loads cleanly.
        let kept = backups(&dir);
        assert_eq!(kept.len(), 1);
        assert_eq!(fs::read(&kept[0]).unwrap(), original);
        assert!(preferences(&dir) == expected);
        assert_eq!(backups(&dir).len(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unreadable_json_is_kept_before_defaults_replace_it() {
        for original in [&b"{\"theme\":\"dark\",\"peerAl"[..], b"\0\0\0\0", b"[]"] {
            let dir = prefs_dir("broken");
            fs::write(dir.join("preferences.json"), original).unwrap();
            assert!(preferences(&dir) == UiPreferencesDto::default());
            save_prefs(&dir, &named("New")).unwrap();
            let kept = backups(&dir);
            assert_eq!(kept.len(), 1);
            assert_eq!(fs::read(&kept[0]).unwrap(), original);
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn preferences_that_another_program_has_saved_are_loaded_and_not_replaced() {
        let dir = prefs_dir("others");
        let path = dir.join("preferences.json");
        let on_disk = || {
            let saved = serde_json::from_slice::<UiPreferencesDto>(&fs::read(&path).unwrap());
            saved.unwrap().peer_aliases["pc1"].clone()
        };
        let others = |alias: &str| serde_json::to_vec(&named(alias)).unwrap();
        let reload = || crate::preferences::reload_unread(&dir);
        let refused = |saved: R<()>| assert_eq!(saved.unwrap_err(), crate::preferences::RELOADED);
        save_prefs(&dir, &named("Office")).unwrap();
        assert!(reload().is_none(), "its own save");

        fs::write(&path, others("Theirs")).unwrap();
        refused(save_prefs(&dir, &named("Mine")));
        assert_eq!(on_disk(), "Theirs");
        assert!(reload().unwrap() == named("Theirs"));
        assert!(reload().is_none());
        save_prefs(&dir, &named("Mine")).unwrap();
        assert_eq!(on_disk(), "Mine");

        // It keeps the file busy, and saves while this save waits.
        let reader = fs::File::open(&path).unwrap();
        let (to, bytes) = (path.clone(), others("Later"));
        refused::then(move || {
            drop(reader);
            fs::write(to, bytes).unwrap();
        });
        refused(save_prefs(&dir, &named("Mine 2")));
        assert_eq!(on_disk(), "Later");
        reload().unwrap();

        // Half a file is no change, and neither is none. What the app knows is saved then.
        fs::write(&path, &others("Half")[..40]).unwrap();
        assert!(reload().is_none());
        save_prefs(&dir, &named("Whole")).unwrap();
        assert_eq!(on_disk(), "Whole");
        fs::remove_file(&path).unwrap();
        assert!(reload().is_none());
        save_prefs(&dir, &named("Again")).unwrap();
        assert_eq!(on_disk(), "Again");
        assert!(backups(&dir).is_empty());
        fs::remove_dir_all(dir).unwrap();

        // There was no file at the start, and somebody else makes one before the first save.
        let dir = prefs_dir("others-first");
        assert!(preferences(&dir) == UiPreferencesDto::default());
        let path = dir.join("preferences.json");
        fs::write(&path, others("Theirs")).unwrap();
        refused(save_prefs(&dir, &named("Mine")));
        assert!(crate::preferences::reload_unread(&dir).unwrap() == named("Theirs"));
        assert_eq!(fs::read(&path).unwrap(), others("Theirs"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn first_preferences_save_keeps_a_file_created_during_installation() {
        let dir = prefs_dir("first-save");
        let path = dir.join("preferences.json");
        let mut mine = preferences(&dir);
        mine.minimize_power_save = false;
        let theirs = named("Office");
        let saved = serde_json::to_vec(&theirs).unwrap();
        refused::before_move(move || fs::write(path, saved).unwrap());
        assert_eq!(
            save_prefs(&dir, &mine).unwrap_err(),
            crate::preferences::RELOADED
        );
        let mut retry = crate::preferences::reload_unread(&dir).unwrap();
        assert!(retry == theirs);
        retry.minimize_power_save = false;
        save_prefs(&dir, &retry).unwrap();
        assert!(preferences(&dir) == retry);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_save_waits_for_a_brief_reader_but_not_forever() {
        let dir = prefs_dir("busy");
        let path = dir.join("preferences.json");
        save_prefs(&dir, &named("Office")).unwrap();
        // Any open handle is enough, even one that shares everything.
        let reader = fs::File::open(&path).unwrap();
        refused::then(move || drop(reader));
        save_prefs(&dir, &named("Home")).unwrap();
        assert!(!refused::is_waiting());
        assert!(preferences(&dir) == named("Home"));

        let reader = fs::File::open(&path).unwrap();
        assert_eq!(
            save_prefs(&dir, &named("Lab")).unwrap_err(),
            crate::host::bridge::FILE_IN_USE
        );
        drop(reader);
        // The failed save left the settings intact. Retry without reopening first.
        assert_eq!(
            fs::read(&path).unwrap(),
            serde_json::to_vec(&named("Home")).unwrap()
        );
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        save_prefs(&dir, &named("Lab")).unwrap();
        assert!(preferences(&dir) == named("Lab"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_locked_file_is_never_overwritten_with_defaults() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = prefs_dir("locked");
        let path = dir.join("preferences.json");
        save_prefs(&dir, &named("Office")).unwrap();
        let hold = fs::OpenOptions::new()
            .read(true)
            // Readers are refused, but a rename over the file would still work.
            .share_mode(windows::Win32::Storage::FileSystem::FILE_SHARE_DELETE.0)
            .open(&path)
            .unwrap();
        assert!(preferences(&dir) == UiPreferencesDto::default());
        assert!(save_prefs(&dir, &UiPreferencesDto::default()).is_err());
        drop(hold);
        // Still refused: the caller's copy was built from defaults.
        assert!(save_prefs(&dir, &UiPreferencesDto::default()).is_err());
        assert!(preferences(&dir) == named("Office"));
        save_prefs(&dir, &named("Home")).unwrap();
        assert!(preferences(&dir) == named("Home"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn hidden_peers_normalize_on_load_and_on_disk() {
        let dir = std::env::temp_dir().join(format!("tnd-hidden-{}", rand::random::<u128>()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("preferences.json");
        let mut prefs = UiPreferencesDto {
            hidden_peer_ids: vec![" pc2 ".into(), "pc1".into(), "pc2".into(), "bad\0id".into()],
            ..UiPreferencesDto::default()
        };
        fs::write(&path, serde_json::to_vec(&prefs).unwrap()).unwrap();
        assert_eq!(preferences(&dir).hidden_peer_ids, ["pc2", "pc1"]);
        save_prefs(&dir, &prefs).unwrap();
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["hiddenPeerIds"], serde_json::json!(["pc2", "pc1"]));
        assert_eq!(preferences(&dir).hidden_peer_ids, ["pc2", "pc1"]);
        prefs.hidden_peer_ids.clear();
        save_prefs(&dir, &prefs).unwrap();
        assert!(preferences(&dir).hidden_peer_ids.is_empty());
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn toolbar_click_only_round_trips_and_ignores_legacy_file_card() {
        let dir = std::env::temp_dir().join(format!("tnd-click-{}", rand::random::<u128>()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("preferences.json");
        let defaults = UiPreferencesDto::default();
        assert!(!defaults.toolbar_click_only);
        assert!(!defaults.monitor_bar_collapsed);
        let mut legacy = serde_json::to_value(defaults).unwrap();
        legacy.as_object_mut().unwrap().remove("toolbarClickOnly");
        legacy
            .as_object_mut()
            .unwrap()
            .remove("monitorBarCollapsed");
        legacy.as_object_mut().unwrap().remove("allowHostCurtain");
        legacy.as_object_mut().unwrap().remove("allowHevc");
        legacy["autoShowFilePullCard"] = true.into();
        legacy["magneticSnap"] = false.into();
        fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        let mut prefs = preferences(&dir);
        assert!(!prefs.toolbar_click_only && !prefs.magnetic_snap);
        assert!(!prefs.monitor_bar_collapsed);
        assert!(!prefs.allow_host_curtain);
        assert!(!prefs.allow_hevc);
        prefs.hidden_toolbar_items = vec![
            "displayMode".into(),
            "hostCurtain".into(),
            "displayMode".into(),
            "unknown".into(),
        ];
        for enabled in [true, false] {
            prefs.toolbar_click_only = enabled;
            prefs.monitor_bar_collapsed = !enabled;
            prefs.allow_host_curtain = enabled;
            prefs.allow_hevc = enabled;
            save_prefs(&dir, &prefs).unwrap();
            let saved: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            assert_eq!(saved["toolbarClickOnly"], enabled);
            assert_eq!(saved["monitorBarCollapsed"], !enabled);
            assert_eq!(saved["allowHostCurtain"], enabled);
            assert_eq!(saved["allowHevc"], enabled);
            let loaded = preferences(&dir);
            assert_eq!(loaded.monitor_bar_collapsed, !enabled);
            assert_eq!(loaded.allow_host_curtain, enabled);
            assert_eq!(loaded.allow_hevc, enabled);
            assert_eq!(loaded.hidden_toolbar_items, ["displayMode", "hostCurtain"]);
            assert!(saved.get("autoShowFilePullCard").is_none());
            assert_eq!(preferences(&dir).toolbar_click_only, enabled);
        }
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn toolbar_upgrade_preserves_custom_and_explicit_show_all() {
        let dir = std::env::temp_dir().join(format!("tnd-toolbar-{}", rand::random::<u128>()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("preferences.json");
        let defaults = preferences(&dir);
        assert!(defaults.toolbar_defaults_v2);
        assert_eq!(
            defaults.hidden_toolbar_items,
            [
                "scale",
                "fileList",
                "magnet",
                "viewOnly",
                "hostCurtain",
                "loupe",
                "pointerPing",
                "keyframe",
                "sas",
                "help",
            ]
        );
        for hidden in [vec![], vec!["quality".to_owned()]] {
            let mut legacy = serde_json::to_value(&defaults).unwrap();
            legacy.as_object_mut().unwrap().remove("toolbarDefaultsV2");
            legacy["hiddenToolbarItems"] = serde_json::json!(hidden);
            fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
            let mut migrated = preferences(&dir);
            assert_eq!(
                &migrated.hidden_toolbar_items,
                if hidden.is_empty() {
                    &defaults.hidden_toolbar_items
                } else {
                    &hidden
                }
            );
            let disk: UiPreferencesDto = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            assert!(disk.toolbar_defaults_v2);
            assert_eq!(disk.hidden_toolbar_items, migrated.hidden_toolbar_items);
            migrated.hidden_toolbar_items.clear();
            save_prefs(&dir, &migrated).unwrap();
            assert!(preferences(&dir).hidden_toolbar_items.is_empty());
        }
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn migrate_ip_identity_and_keep_node_fingerprint_after_readdressing() {
        let dir = std::env::temp_dir().join(format!("tnd-id-{}", rand::random::<u128>()));
        fs::create_dir(&dir).unwrap();
        let mut scope = Scope {
            network: "example.ts.net".into(),
            name: "test-machine".into(),
            ip: "100.64.0.5".parse().unwrap(),
            self_peer_id: None,
        };
        let first = identity(&dir, &scope).unwrap().fingerprint_sha256.clone();
        let old = dir.join(format!(
            "identity-{}.bin",
            key(&scope.network, &scope.ip.to_string())
        ));
        let ciphertext = fs::read(&old).unwrap();
        scope.self_peer_id = Some("node1".into());
        assert_eq!(identity(&dir, &scope).unwrap().fingerprint_sha256, first);
        assert!(!old.exists());
        let new = dir.join(format!("identity-{}.bin", key(&scope.network, "node1")));
        assert_eq!(fs::read(&new).unwrap(), ciphertext);
        scope.ip = "100.64.0.9".parse().unwrap();
        assert_eq!(identity(&dir, &scope).unwrap().fingerprint_sha256, first);
        fs::remove_file(new).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn an_identity_that_appears_meanwhile_is_used_and_not_replaced() {
        let mut scope = Scope {
            network: "example.ts.net".into(),
            name: "test-machine".into(),
            ip: "100.64.0.5".parse().unwrap(),
            self_peer_id: Some("node1".into()),
        };
        let name = |node: &str| format!("identity-{}.bin", key("example.ts.net", node));
        let backup = prefs_dir("id-backup");
        let restored = identity(&backup, &scope)
            .unwrap()
            .fingerprint_sha256
            .clone();
        let ciphertext = fs::read(backup.join(name("node1"))).unwrap();

        // A backup puts it back right before a new one or the old one is put there.
        for migrated in [false, true] {
            let dir = prefs_dir("id-restored");
            if migrated {
                scope.self_peer_id = None;
                assert_ne!(identity(&dir, &scope).unwrap().fingerprint_sha256, restored);
                scope.self_peer_id = Some("node1".into());
            }
            let path = dir.join(name("node1"));
            let (to, bytes) = (path.clone(), ciphertext.clone());
            refused::before_move(move || fs::write(to, bytes).unwrap());
            assert_eq!(
                identity(&dir, &scope).unwrap().fingerprint_sha256,
                restored,
                "migrated: {migrated}"
            );
            assert_eq!(fs::read(&path).unwrap(), ciphertext);
            // The old one is not lost, and no file is left over.
            assert_eq!(dir.join(name("100.64.0.5")).exists(), migrated);
            assert_eq!(fs::read_dir(&dir).unwrap().count(), 1 + migrated as usize);
            fs::remove_dir_all(dir).unwrap();
        }

        // Somebody else has moved the old one at the same moment.
        let dir = prefs_dir("id-moved");
        scope.self_peer_id = None;
        let first = identity(&dir, &scope).unwrap().fingerprint_sha256.clone();
        scope.self_peer_id = Some("node1".into());
        let (from, to) = (dir.join(name("100.64.0.5")), dir.join(name("node1")));
        refused::before_move(move || fs::rename(from, to).unwrap());
        assert_eq!(identity(&dir, &scope).unwrap().fingerprint_sha256, first);
        fs::remove_dir_all(dir).unwrap();
        fs::remove_dir_all(backup).unwrap();
    }

    #[test]
    fn explicit_retrust_requires_current_challenge_and_revoke_removes_pin() {
        let dir = prefs_dir("pin");
        let peer = VerifiedPeer {
            peer_id: format!("node-{}", rand::random::<u128>()),
            tailnet_name: "example.test".into(),
            tags: vec!["tag:office".into()],
            tags_verified: true,
            tailscale_ip: "100.64.1.2".parse().unwrap(),
            host_name: "Office".into(),
            dns_name: "office.example.ts.net".into(),
            verified_at_unix: 1,
            ttl_secs: 120,
        };
        let path = pin_path(&dir, &peer);
        let expected = "01".repeat(32);
        let actual = "ab".repeat(32);
        let approve = |fp: &str| trust(&dir, &peer.peer_id, fp, |_| Ok(()));
        let challenge = || {
            PIN_CHANGES.lock().unwrap().insert(
                path.clone(),
                Arc::new(PendingChange {
                    peer: peer.clone(),
                    expected: expected.clone(),
                    actual: actual.clone(),
                    deadline: Instant::now() + Duration::from_secs(20),
                }),
            );
        };
        remember(&path, &expected, true).unwrap();
        assert!(remember(&path, &actual, false).is_err());
        assert!(approve(&actual).is_err());
        challenge();
        for wrong in [&"g".repeat(64), &"a".repeat(62), &"cd".repeat(32)] {
            assert!(approve(wrong).is_err());
        }
        let denied = trust(&dir, &peer.peer_id, &actual, |prior| {
            assert_eq!(prior, &peer);
            Err(crate::device_access::TAG_NOT_ALLOWED.into())
        });
        assert_eq!(denied.unwrap_err(), crate::device_access::TAG_NOT_ALLOWED);
        // A second prompt for the same pin must not inherit the first reply.
        assert!(trust(&dir, &peer.peer_id, &actual, |_| {
            challenge();
            Ok(())
        })
        .is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);
        assert!(approve(&actual.to_ascii_uppercase()).unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), actual);
        assert!(approve(&actual).is_err());
        assert!(revoke(&path).unwrap());
        assert!(remember(&path, &actual, false).is_err());
        assert!(!revoke(&path).unwrap());
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn v13_loupe_filter_and_dismissals_round_trip_and_a_bad_value_costs_nothing_else() {
        let dir = std::env::temp_dir().join(format!("tnd-v13-{}", rand::random::<u128>()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("preferences.json");
        // A file from before v1.3 has none of the new keys.
        let mut legacy = serde_json::to_value(UiPreferencesDto::default()).unwrap();
        for key in [
            "loupeShape",
            "loupeSize",
            "loupeZoom",
            "launcherFilter",
            "dismissedKeyExpiries",
        ] {
            assert!(legacy.as_object_mut().unwrap().remove(key).is_some());
        }
        legacy["magneticSnap"] = false.into();
        fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        let mut prefs = preferences(&dir);
        assert!(!prefs.magnetic_snap);
        assert_eq!(
            (prefs.loupe_shape.as_str(), prefs.loupe_size.as_str()),
            ("square", "md")
        );
        assert_eq!(prefs.loupe_zoom, 2.0);
        assert_eq!(prefs.launcher_filter.tier, "all");
        assert!(prefs.dismissed_key_expiries.is_empty());

        prefs.loupe_shape = "rounded".into();
        prefs.loupe_size = "sm".into();
        prefs.loupe_zoom = 1.5;
        prefs.launcher_filter.tier = "unblocked".into();
        prefs.launcher_filter.exclude_locked = true;
        prefs
            .dismissed_key_expiries
            .insert("node-a".into(), 1_900_000_000);
        save_prefs(&dir, &prefs).unwrap();
        let mut saved: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["loupeShape"], "rounded");
        assert_eq!(saved["loupeZoom"], 1.5);
        assert_eq!(saved["launcherFilter"]["tier"], "unblocked");
        assert_eq!(saved["launcherFilter"]["excludeLocked"], true);
        assert_eq!(saved["dismissedKeyExpiries"]["node-a"], 1_900_000_000u64);
        let loaded = preferences(&dir);
        assert_eq!(
            (loaded.loupe_shape.as_str(), loaded.loupe_size.as_str()),
            ("rounded", "sm")
        );
        assert_eq!(loaded.launcher_filter, prefs.launcher_filter);
        assert_eq!(loaded.dismissed_key_expiries, prefs.dismissed_key_expiries);

        // Values the app cannot show are repaired on load. Before v1.3 an
        // invalid file meant losing every preference in it.
        saved["loupeShape"] = "star".into();
        saved["loupeZoom"] = 7.into();
        saved["launcherFilter"]["tier"] = "vip".into();
        fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
        let repaired = preferences(&dir);
        assert_eq!(
            (repaired.loupe_shape.as_str(), repaired.loupe_size.as_str()),
            ("square", "sm")
        );
        assert_eq!(repaired.loupe_zoom, 4.0);
        assert_eq!(repaired.launcher_filter.tier, "all");
        assert!(repaired.launcher_filter.exclude_locked && !repaired.magnetic_snap);
        assert_eq!(repaired.dismissed_key_expiries["node-a"], 1_900_000_000);
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }
}

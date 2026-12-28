use super::TailnetError;
use std::{
    io::{self, Read},
    net::Ipv4Addr,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{mpsc, Mutex},
    thread,
    time::{Duration, Instant},
};
use windows::{
    core::{HSTRING, PCWSTR},
    Win32::{
        Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS},
        NetworkManagement::{IpHelper::*, Ndis::IfOperStatusUp},
        Networking::WinSock::{AF_INET, SOCKADDR_IN},
        Security::{
            Cryptography::{CertGetNameStringW, CERT_NAME_SIMPLE_DISPLAY_TYPE},
            WinTrust::*,
        },
        System::{
            Com::CoTaskMemFree,
            Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6464KEY},
        },
        UI::Shell::{
            FOLDERID_ProgramFiles, FOLDERID_ProgramFilesX86, SHGetKnownFolderPath, KF_FLAG_DEFAULT,
        },
    },
};

const ONLINE_TRUST_RETRY_COOLDOWN: Duration = Duration::from_secs(30);
static ONLINE_TRUST_GATE: Mutex<Option<Instant>> = Mutex::new(None);

fn known_folder(id: &windows::core::GUID) -> Option<PathBuf> {
    // SAFETY: Copy the allocated, terminated path before returning it to COM.
    unsafe {
        let path = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        let value = path.to_string().ok().map(PathBuf::from);
        CoTaskMemFree(Some(path.0.cast()));
        value.filter(|p| p.is_absolute())
    }
}

pub(crate) fn program_files() -> Option<PathBuf> {
    known_folder(&FOLDERID_ProgramFiles)
}

pub(crate) fn program_files_x86() -> Option<PathBuf> {
    known_folder(&FOLDERID_ProgramFilesX86)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrustVerifyResult {
    Trusted,
    ChainUnresolved,
    Rejected,
}

fn is_chain_resolution_error(status: i32) -> bool {
    const CERT_E_UNTRUSTEDROOT: i32 = 0x800B_0109_u32 as i32;
    const CERT_E_CHAINING: i32 = 0x800B_010A_u32 as i32;
    const CERT_E_UNTRUSTEDCA: i32 = 0x800B_0112_u32 as i32;
    matches!(
        status,
        CERT_E_UNTRUSTEDROOT | CERT_E_CHAINING | CERT_E_UNTRUSTEDCA
    )
}

fn verify_tailscale_signature(path: &Path, cache_only: bool) -> TrustVerifyResult {
    let wide = HSTRING::from(path.as_os_str());
    let mut file = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: PCWSTR(wide.as_ptr()),
        ..Default::default()
    };
    let mut trust = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        dwStateAction: WTD_STATEACTION_VERIFY,
        dwProvFlags: if cache_only {
            WTD_CACHE_ONLY_URL_RETRIEVAL
        } else {
            WINTRUST_DATA_PROVIDER_FLAGS(0)
        },
        Anonymous: WINTRUST_DATA_0 { pFile: &mut file },
        ..Default::default()
    };
    let mut policy = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // SAFETY: Verify and close use the same live structures. Signer pointers
    // are owned by WinTrust and never dereferenced after STATEACTION_CLOSE.
    unsafe {
        let status = WinVerifyTrustEx(None, &mut policy, &mut trust);
        let name = (status == 0)
            .then(|| {
                let data = WTHelperProvDataFromStateData(trust.hWVTStateData);
                if data.is_null() {
                    return None;
                }
                let signer = WTHelperGetProvSignerFromChain(data, 0, false, 0).as_ref()?;
                if signer.csCertChain == 0 {
                    return None;
                }
                let cert = signer.pasCertChain.as_ref()?.pCert;
                if cert.is_null() {
                    return None;
                }
                let mut buf = [0; 256];
                let n = CertGetNameStringW(
                    cert,
                    CERT_NAME_SIMPLE_DISPLAY_TYPE,
                    0,
                    None,
                    Some(&mut buf),
                ) as usize;
                (n > 1 && n < buf.len()).then(|| String::from_utf16_lossy(&buf[..n - 1]))
            })
            .flatten();
        trust.dwStateAction = WTD_STATEACTION_CLOSE;
        WinVerifyTrustEx(None, &mut policy, &mut trust);
        if status == 0 {
            if matches!(
                name.as_deref(),
                Some("Tailscale Inc." | "Tailscale Inc" | "Tailscale, Inc.")
            ) {
                TrustVerifyResult::Trusted
            } else {
                TrustVerifyResult::Rejected
            }
        } else if is_chain_resolution_error(status) {
            TrustVerifyResult::ChainUnresolved
        } else {
            TrustVerifyResult::Rejected
        }
    }
}

fn verify_with_online_fallback(
    gate: &Mutex<Option<Instant>>,
    now: Instant,
    mut cache_check: impl FnMut() -> TrustVerifyResult,
    online_check: impl FnOnce() -> TrustVerifyResult,
) -> bool {
    match cache_check() {
        TrustVerifyResult::Trusted => return true,
        TrustVerifyResult::Rejected => return false,
        TrustVerifyResult::ChainUnresolved => {}
    }
    let mut last_attempt = gate.lock().unwrap_or_else(|e| e.into_inner());
    // Another thread may have just warmed the Windows certificate store cache.
    match cache_check() {
        TrustVerifyResult::Trusted => return true,
        TrustVerifyResult::Rejected => return false,
        TrustVerifyResult::ChainUnresolved => {}
    }
    if last_attempt
        .is_some_and(|at| now.saturating_duration_since(at) < ONLINE_TRUST_RETRY_COOLDOWN)
    {
        return false;
    }
    *last_attempt = Some(now);
    online_check() == TrustVerifyResult::Trusted
}

pub(crate) fn signed_by_tailscale(path: &Path) -> bool {
    // Fast local-cache check first; fall back to standard Windows AIA/CTL chain
    // retrieval ONLY on chain/root resolution errors (fresh systems missing cached
    // DigiCert Trusted Root G4), never on unsigned/tampered/wrong-publisher files.
    verify_with_online_fallback(
        &ONLINE_TRUST_GATE,
        Instant::now(),
        || verify_tailscale_signature(path, true),
        || verify_tailscale_signature(path, false),
    )
}

// Keep one literal interface name across CLI verification and COM readback.
pub(crate) fn literal_alias(name: &str) -> bool {
    !name.is_empty()
        && name.trim() == name
        && !name.eq_ignore_ascii_case("Any")
        && !name.chars().any(|c| {
            c.is_control() || matches!(c, '*' | '?' | '[' | ']' | '\'' | '"' | ',' | '\x60')
        })
}

pub(crate) fn tailscale_name(name: &str) -> bool {
    name.split(' ')
        .next()
        .is_some_and(|part| part.eq_ignore_ascii_case("Tailscale"))
}

fn verified_alias(name: &str, description: &str) -> bool {
    let desc = description.to_ascii_lowercase();
    literal_alias(name)
        && (desc.contains("tailscale")
            || (tailscale_name(name) && (desc.contains("wintun") || desc.contains("wireguard"))))
}

pub(crate) fn adapter(ip: Ipv4Addr) -> Result<String, TailnetError> {
    let deny =
        || TailnetError::TailscaleUnavailable("missing or ambiguous Tailscale adapter".into());
    let mut size = 16 * 1024;
    for _ in 0..3 {
        if size == 0 || size > 8 * 1024 * 1024 {
            return Err(deny());
        }
        let mut words = vec![0u64; (size as usize).div_ceil(8)];
        let mut head = words.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        let mut found = None;
        // SAFETY: GetAdaptersAddresses populates linked structures and strings
        // inside this aligned allocation. Only IPv4 sockaddr records are read.
        unsafe {
            let result = GetAdaptersAddresses(
                AF_INET.0 as u32,
                GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER,
                None,
                Some(head),
                &mut size,
            );
            if result == ERROR_BUFFER_OVERFLOW.0 {
                continue;
            }
            if result != 0 {
                return Err(deny());
            }
            while let Some(item) = head.as_ref() {
                head = item.Next;
                if item.OperStatus != IfOperStatusUp {
                    continue;
                }
                let mut unicast = item.FirstUnicastAddress;
                while let Some(addr) = unicast.as_ref() {
                    unicast = addr.Next;
                    let sock = addr.Address;
                    if sock.iSockaddrLength < size_of::<SOCKADDR_IN>() as i32
                        || sock.lpSockaddr.is_null()
                    {
                        continue;
                    }
                    let v4 = &*sock.lpSockaddr.cast::<SOCKADDR_IN>();
                    if v4.sin_family != AF_INET
                        || v4.sin_addr.S_un.S_addr.to_ne_bytes() != ip.octets()
                    {
                        continue;
                    }
                    if found.is_some() || item.Description.is_null() || item.FriendlyName.is_null()
                    {
                        return Err(deny());
                    }
                    let desc = item.Description.to_string().map_err(|_| deny())?;
                    let name = item.FriendlyName.to_string().map_err(|_| deny())?;
                    if !verified_alias(&name, &desc) {
                        return Err(deny());
                    }
                    found = Some(name);
                }
            }
        }
        return found.ok_or_else(deny);
    }
    Err(deny())
}

const MAX_OUTPUT: usize = 8 * 1024 * 1024;
fn capped(reader: impl Read) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(MAX_OUTPUT as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_OUTPUT {
        return Err(io::Error::other("command output exceeds 8 MiB"));
    }
    Ok(bytes)
}

pub(crate) fn read_hklm_string(subkey: &str, value_name: &str) -> Option<String> {
    const MAX_VALUE_BYTES: u32 = 1024;
    let subkey_w = HSTRING::from(subkey);
    let value_w = HSTRING::from(value_name);
    let flags = RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY;
    let mut bytes = 0u32;
    // SAFETY: Query buffer size first from HKLM 64-bit view, then read into an
    // appropriately sized UTF-16 buffer with RRF_RT_REG_SZ NUL-termination.
    unsafe {
        if RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey_w.as_ptr()),
            PCWSTR(value_w.as_ptr()),
            flags,
            None,
            None,
            Some(&mut bytes),
        ) != ERROR_SUCCESS
            || !(2..=MAX_VALUE_BYTES).contains(&bytes)
        {
            return None;
        }
        let mut buf = vec![0u16; (bytes as usize).div_ceil(2)];
        let mut out_bytes = (buf.len() * 2) as u32;
        if RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey_w.as_ptr()),
            PCWSTR(value_w.as_ptr()),
            flags,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut out_bytes),
        ) != ERROR_SUCCESS
        {
            return None;
        }
        let units = (out_bytes as usize / 2).min(buf.len());
        let trimmed_len = buf[..units]
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(units);
        Some(String::from_utf16_lossy(&buf[..trimmed_len]))
    }
}

pub(crate) fn read_unattended_registry_policies() -> (Option<String>, Option<String>) {
    (
        read_hklm_string(r"SOFTWARE\Policies\Tailscale", "UnattendedMode"),
        read_hklm_string(r"SOFTWARE\Tailscale IPN", "UnattendedMode"),
    )
}

fn recv_timeout_error(err: mpsc::RecvTimeoutError) -> io::Error {
    match err {
        mpsc::RecvTimeoutError::Timeout => io::Error::from(io::ErrorKind::TimedOut),
        mpsc::RecvTimeoutError::Disconnected => io::Error::from(io::ErrorKind::BrokenPipe),
    }
}

pub(crate) fn run_with_timeout_output(
    cmd: &mut Command,
    timeout: Duration,
) -> io::Result<(bool, Vec<u8>)> {
    let deadline = Instant::now() + timeout;
    let mut child = cmd
        .creation_flags(0x08000000)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let stdout = child.stdout.take().expect("piped stdout");
    let (tx, rx) = mpsc::sync_channel(1);
    let reader = match thread::Builder::new().spawn(move || {
        let _ = tx.send(capped(stdout));
    }) {
        Ok(handle) => handle,
        Err(err) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(err);
        }
    };
    let result = (|| {
        let bytes = match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(read) => {
                let _ = reader.join();
                read?
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = reader.join();
                return Err(recv_timeout_error(mpsc::RecvTimeoutError::Disconnected));
            }
            Err(err) => return Err(recv_timeout_error(err)),
        };
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok((status.success(), bytes));
            }
            if Instant::now() >= deadline {
                return Err(io::Error::from(io::ErrorKind::TimedOut));
            }
            thread::sleep(Duration::from_millis(10));
        }
    })();
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

pub(crate) fn run_with_timeout(cmd: &mut Command, timeout: Duration) -> io::Result<Vec<u8>> {
    let (success, bytes) = run_with_timeout_output(cmd, timeout)?;
    if success {
        Ok(bytes)
    } else {
        Err(io::Error::other("command failed"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn adapter_name_must_be_a_single_literal_with_tailscale_evidence() {
        for name in ["Tailscale", "Tailscale 2", "tAiLsCaLe 회사"] {
            assert!(verified_alias(name, "Wintun Userspace Tunnel"));
            assert!(verified_alias(name, "WireGuard Tunnel"));
        }
        assert!(verified_alias("회사 터널", "Tailscale Tunnel"));
        assert!(!verified_alias("other", "Wintun"));
        assert!(!verified_alias("Other Tailscale", "Wintun"));
        assert!(!verified_alias("TailscaleFake", "WireGuard"));
        assert!(!verified_alias("Tailscale", "Ethernet controller"));
        for bad in [
            "",
            " ",
            "Any",
            "Tailscale ",
            "Tailscale,Ethernet",
            "Tailscale *",
            "Tailscale ?",
            "Tailscale [",
            "Tailscale ]",
            "Tailscale '",
            "Tailscale \"",
            "Tailscale \x60",
            "Tailscale \0",
            "Tailscale \n",
            "Tailscale \x7f",
        ] {
            assert!(!verified_alias(bad, "Tailscale"), "{bad:?}");
        }
    }

    #[test]
    fn output_bounded() {
        assert_eq!(capped(&b"ok"[..]).unwrap(), b"ok");
        assert!(capped(io::repeat(0)).is_err());
    }

    #[test]
    fn recv_timeout_error_distinguishes_timeout_from_disconnect() {
        assert_eq!(
            recv_timeout_error(mpsc::RecvTimeoutError::Timeout).kind(),
            io::ErrorKind::TimedOut
        );
        assert_eq!(
            recv_timeout_error(mpsc::RecvTimeoutError::Disconnected).kind(),
            io::ErrorKind::BrokenPipe
        );
    }

    #[test]
    fn signature_verification_falls_back_only_on_chain_error_and_respects_cooldown() {
        let gate = Mutex::new(None);
        let t0 = Instant::now();
        // Cache hit short-circuits without touching online verification.
        assert!(verify_with_online_fallback(
            &gate,
            t0,
            || TrustVerifyResult::Trusted,
            || panic!("unexpected online")
        ));
        assert!(gate.lock().unwrap().is_none());

        // Terminal rejection (unsigned / tampered / wrong signer) never triggers online fallback.
        assert!(!verify_with_online_fallback(
            &gate,
            t0,
            || TrustVerifyResult::Rejected,
            || panic!("rejected binaries must never trigger online lookup")
        ));
        assert!(gate.lock().unwrap().is_none());

        // Chain unresolved triggers online fallback and arms cooldown timestamp.
        let mut online_calls = 0usize;
        assert!(verify_with_online_fallback(
            &gate,
            t0,
            || TrustVerifyResult::ChainUnresolved,
            || {
                online_calls += 1;
                TrustVerifyResult::Trusted
            }
        ));
        assert_eq!(online_calls, 1);

        // Repeated chain miss within cooldown does not re-run online check.
        assert!(!verify_with_online_fallback(
            &gate,
            t0 + Duration::from_secs(5),
            || TrustVerifyResult::ChainUnresolved,
            || {
                online_calls += 1;
                TrustVerifyResult::ChainUnresolved
            }
        ));
        assert_eq!(online_calls, 1);

        // After cooldown elapses, online fallback runs again.
        assert!(verify_with_online_fallback(
            &gate,
            t0 + ONLINE_TRUST_RETRY_COOLDOWN,
            || TrustVerifyResult::ChainUnresolved,
            || {
                online_calls += 1;
                TrustVerifyResult::Trusted
            }
        ));
        assert_eq!(online_calls, 2);
    }
}

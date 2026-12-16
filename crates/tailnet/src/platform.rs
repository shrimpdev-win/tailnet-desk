use super::TailnetError;
use std::{
    io::{self, Read},
    net::Ipv4Addr,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use windows::{
    core::{HSTRING, PCWSTR},
    Win32::{
        Foundation::ERROR_BUFFER_OVERFLOW,
        NetworkManagement::{IpHelper::*, Ndis::IfOperStatusUp},
        Networking::WinSock::{AF_INET, SOCKADDR_IN},
        Security::{
            Cryptography::{CertGetNameStringW, CERT_NAME_SIMPLE_DISPLAY_TYPE},
            WinTrust::*,
        },
        System::Com::CoTaskMemFree,
        UI::Shell::{FOLDERID_ProgramFiles, SHGetKnownFolderPath, KF_FLAG_DEFAULT},
    },
};

pub(crate) fn program_files() -> Option<PathBuf> {
    // SAFETY: Copy the allocated, terminated path before returning it to COM.
    unsafe {
        let path = SHGetKnownFolderPath(&FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, None).ok()?;
        let value = path.to_string().ok().map(PathBuf::from);
        CoTaskMemFree(Some(path.0.cast()));
        value.filter(|p| p.is_absolute())
    }
}

pub(crate) fn signed_by_tailscale(path: &Path) -> bool {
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
        dwProvFlags: WTD_CACHE_ONLY_URL_RETRIEVAL,
        Anonymous: WINTRUST_DATA_0 { pFile: &mut file },
        ..Default::default()
    };
    let mut policy = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // SAFETY: Verify and close use the same live structures. Signer pointers
    // are owned by WinTrust and never dereferenced after STATEACTION_CLOSE.
    unsafe {
        let ok = WinVerifyTrustEx(None, &mut policy, &mut trust) == 0;
        let name = ok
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
        matches!(
            name.as_deref(),
            Some("Tailscale Inc." | "Tailscale Inc" | "Tailscale, Inc.")
        )
    }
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

pub(crate) fn run(cmd: &mut Command) -> io::Result<Vec<u8>> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut child = cmd
        .creation_flags(0x08000000)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let stdout = child.stdout.take().expect("piped stdout");
    let (tx, rx) = mpsc::sync_channel(1);
    let reader = thread::Builder::new().spawn(move || {
        let _ = tx.send(capped(stdout));
    });
    let result = (|| {
        reader?;
        let bytes = rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;
        loop {
            if let Some(status) = child.try_wait()? {
                if status.success() {
                    return Ok(bytes);
                }
                return Err(io::Error::other(format!("command failed: {status}")));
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
}

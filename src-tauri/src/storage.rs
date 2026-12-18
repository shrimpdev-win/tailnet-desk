use crate::state::{Scope, UiPreferencesDto, R};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    io::Write,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, OnceLock},
    time::{Duration, Instant},
};
use tailnet_desk_tailnet::{CliTailscaleClient, TailscaleClient, TlsIdentity, VerifiedPeer};
use tauri::{AppHandle, Emitter, Manager, WebviewWindow};
use windows::{
    core::{HSTRING, PCWSTR},
    Win32::{
        Foundation::{LocalFree, HLOCAL, HWND},
        Security::Cryptography::{
            CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
        },
        Storage::FileSystem::{MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH},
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
    let tmp = path.with_extension(format!("{}.tmp", rand::random::<u128>()));
    let mut file = fs::File::create_new(&tmp).map_err(|e| e.to_string())?;
    let write = file.write_all(bytes).and_then(|_| file.sync_all());
    drop(file);
    if let Err(e) = write {
        let _ = fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    // SAFETY: The temporary file resides in the same directory as its destination.
    let result = unsafe {
        MoveFileExW(
            &HSTRING::from(tmp.as_os_str()),
            &HSTRING::from(path.as_os_str()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result.map_err(|e| e.to_string())
}

pub fn preferences(dir: &Path) -> UiPreferencesDto {
    fs::read(dir.join("preferences.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<UiPreferencesDto>(&b).ok())
        .and_then(|mut prefs| {
            prefs.validate().ok()?;
            if !prefs.toolbar_defaults_v2 {
                if prefs.hidden_toolbar_items.is_empty() {
                    prefs.hidden_toolbar_items = UiPreferencesDto::default().hidden_toolbar_items;
                }
                prefs.toolbar_defaults_v2 = true;
                if save_prefs(dir, &prefs).is_err() {
                    tracing::warn!("Toolbar migration could not be saved");
                }
            }
            Some(prefs)
        })
        .unwrap_or_default()
}
pub fn save_prefs(dir: &Path, prefs: &UiPreferencesDto) -> R<()> {
    let mut prefs = prefs.clone();
    prefs.hidden_peer_ids = crate::state::normalize_hidden_peers(&prefs.hidden_peer_ids);
    save(
        &dir.join("preferences.json"),
        &serde_json::to_vec(&prefs).map_err(|e| e.to_string())?,
    )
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
    let migrate = path != legacy
        && !path.try_exists().map_err(|e| e.to_string())?
        && legacy.try_exists().map_err(|e| e.to_string())?;
    let source = if migrate { &legacy } else { &path };
    if source.try_exists().map_err(|e| e.to_string())? {
        let mut stored = fs::read(source).map_err(|e| e.to_string())?;
        let data = protect(&mut stored, false)?;
        let (cert_der, key_der): (Vec<u8>, Vec<u8>) =
            serde_json::from_slice(&data).map_err(|_| "Invalid host identity")?;
        let fingerprint_sha256 = format!("{:x}", Sha256::digest(&cert_der));
        if migrate {
            // Move only the original DPAPI ciphertext. Never reuse a migrated IP for a new node.
            fs::rename(&legacy, &path).map_err(|e| e.to_string())?;
        }
        return Ok(TlsIdentity {
            cert_der,
            key_der,
            fingerprint_sha256,
        });
    }
    let value =
        TlsIdentity::generate_self_signed(&scope.name, scope.ip).map_err(|e| e.to_string())?;
    let mut data = Zeroizing::new(
        serde_json::to_vec(&(&value.cert_der, &value.key_der))
            .map_err(|_| "Identity serialization failed")?,
    );
    save(&path, &protect(&mut data, true)?)?;
    Ok(value)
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
pub fn fingerprint(path: &Path, addr: SocketAddr, owner: isize) -> R<(String, bool)> {
    if path.try_exists().map_err(|e| e.to_string())? {
        let saved = fs::read_to_string(path).map_err(|e| e.to_string())?;
        return Ok((normalized_fingerprint(&saved)?, false));
    }
    let fp = probe_fingerprint(addr)?;
    let text=HSTRING::from(format!("호스트 {addr}의 설정 화면에 표시된 SHA-256 지문과 일치합니까?\n\n{fp}\n\n직접 확인한 경우에만 예를 선택하세요."));
    // SAFETY: The modal prompt borrows valid UTF-16 strings until return.
    let choice = unsafe {
        MessageBoxW(
            HWND(owner as *mut _),
            &text,
            &HSTRING::from("TailnetDesk · 호스트 확인"),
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
    expected: String,
    actual: String,
    deadline: Instant,
}

static PIN_CHANGES: LazyLock<Mutex<HashMap<PathBuf, PendingChange>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn normalized_fingerprint(raw: &str) -> R<String> {
    if raw.len() != 64 || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Expected a 32-byte SHA-256 fingerprint in hex".into());
    }
    Ok(raw.to_ascii_lowercase())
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
    let actual = probe_fingerprint(addr)?;
    if actual.eq_ignore_ascii_case(expected) {
        return Ok(false);
    }
    let current = CliTailscaleClient::new()
        .verify_peer(peer.tailscale_ip)
        .map_err(|e| e.to_string())?;
    if peer.peer_id != current.peer_id
        || peer.tailnet_name != current.tailnet_name
        || current.is_expired(crate::state::now_unix()?)
    {
        return Err("Peer changed during fingerprint verification".into());
    }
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
            PendingChange {
                expected: saved,
                actual: actual.clone(),
                deadline: now + Duration::from_secs(120),
            },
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
    if window.label() != "main" {
        return Err("Launcher required".into());
    }
    let peer = known_peer_key(peer_id)?;
    Ok(directory(app)?.join(format!("peer-{peer}.sha256")))
}

fn trust(path: &Path, raw: &str) -> R<bool> {
    let fp = normalized_fingerprint(raw)?;
    let mut changes = PIN_CHANGES
        .lock()
        .map_err(|_| "Fingerprint store unavailable")?;
    let change = changes.get(path).ok_or("No pending fingerprint change")?;
    if change.deadline <= Instant::now()
        || change.actual != fp
        || fs::read_to_string(path).map_err(|e| e.to_string())? != change.expected
    {
        return Err("Fingerprint changed or expired. Reconnect to verify again.".into());
    }
    crate::device_access::remove_for_pin(path)?;
    save(path, fp.as_bytes())?;
    changes.remove(path);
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
    crate::transport::blocking(move || {
        trust(
            &launcher_pin_path(&app, &window, &peer_id)?,
            &fingerprint_sha256,
        )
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
        let mut legacy = serde_json::to_value(defaults).unwrap();
        legacy.as_object_mut().unwrap().remove("toolbarClickOnly");
        legacy.as_object_mut().unwrap().remove("allowHostCurtain");
        legacy["autoShowFilePullCard"] = true.into();
        legacy["magneticSnap"] = false.into();
        fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        let mut prefs = preferences(&dir);
        assert!(!prefs.toolbar_click_only && !prefs.magnetic_snap);
        assert!(!prefs.allow_host_curtain);
        prefs.hidden_toolbar_items = vec![
            "displayMode".into(),
            "hostCurtain".into(),
            "displayMode".into(),
            "unknown".into(),
        ];
        for enabled in [true, false] {
            prefs.toolbar_click_only = enabled;
            prefs.allow_host_curtain = enabled;
            save_prefs(&dir, &prefs).unwrap();
            let saved: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            assert_eq!(saved["toolbarClickOnly"], enabled);
            assert_eq!(saved["allowHostCurtain"], enabled);
            let loaded = preferences(&dir);
            assert_eq!(loaded.allow_host_curtain, enabled);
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
    fn explicit_retrust_requires_current_challenge_and_revoke_removes_pin() {
        let path = std::env::temp_dir().join(format!("tnd-pin-{}.sha256", rand::random::<u128>()));
        let expected = "01".repeat(32);
        let actual = "ab".repeat(32);
        remember(&path, &expected, true).unwrap();
        assert!(remember(&path, &actual, false).is_err());
        assert!(trust(&path, &actual).is_err());
        PIN_CHANGES.lock().unwrap().insert(
            path.clone(),
            PendingChange {
                expected: expected.clone(),
                actual: actual.clone(),
                deadline: Instant::now() + Duration::from_secs(20),
            },
        );
        for wrong in [&"g".repeat(64), &"a".repeat(62), &"cd".repeat(32)] {
            assert!(trust(&path, wrong).is_err());
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);
        assert!(trust(&path, &actual.to_ascii_uppercase()).unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), actual);
        assert!(trust(&path, &actual).is_err());
        assert!(revoke(&path).unwrap());
        assert!(remember(&path, &actual, false).is_err());
        assert!(!revoke(&path).unwrap());
    }
}

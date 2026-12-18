//! Reveal only verified downloads owned by this live session and console user.
use super::*;
use std::os::windows::io::FromRawHandle;
use tailnet_desk_protocol::{
    transfer_reason::{DESKTOP, DESTINATION, OPEN_FAILED, RATE_LIMITED, UNKNOWN, USER},
    EXT_REMOTE_FILE_REVEAL,
};
use windows::{
    core::{HSTRING, PWSTR},
    Win32::System::{
        Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock},
        Threading::{
            CreateProcessAsUserW, CREATE_BREAKAWAY_FROM_JOB, CREATE_UNICODE_ENVIRONMENT,
            PROCESS_CREATION_FLAGS, PROCESS_INFORMATION, STARTUPINFOW,
        },
    },
};

fn explorer_creation_flags() -> PROCESS_CREATION_FLAGS {
    CREATE_UNICODE_ENVIRONMENT | CREATE_BREAKAWAY_FROM_JOB
}

#[derive(Clone)]
pub(super) struct CompletedReceive {
    pub(super) session_id: String,
    pub(super) peer_id: String,
    pub(super) transfer_id: String,
    pub(super) instance_id: u64,
    pub(super) dir_path: PathBuf,
    pub(super) final_dir_path: PathBuf,
    pub(super) saved_name: String,
    pub(super) user_sid: Option<String>,
}

impl FileActor {
    pub(super) fn user_sid(&self) -> Result<Option<String>, FileError> {
        let Some(token) = self.token_handle() else {
            return Ok(None);
        };
        let session = crate::current_session().ok_or(USER)?;
        let mut check = crate::helper::console_user::Check::new("file_owner", session);
        Ok(Some(check.inspect(token)?.sid))
    }
}

impl FileTransferRegistry {
    pub(super) fn record_completed(&self, record: CompletedReceive) {
        let mut state = self.lock();
        // A sealed rename may finish after session teardown. Never restore its authority.
        if !state.active.get(&record.transfer_id).is_some_and(|p| {
            p.instance_id == record.instance_id
                && p.sealed
                && !p.session_ended
                && p.session_id == record.session_id
                && p.peer_id == record.peer_id
        }) {
            return;
        }
        if state.completed.len() == 64 {
            state.completed.pop_front();
        }
        state.completed.push_back(record);
    }

    fn lookup_reveal(
        &self,
        session: &str,
        peer: &str,
        id: &str,
        now: Instant,
    ) -> Result<CompletedReceive, &'static str> {
        let mut state = self.lock();
        let times = state.reveal_times.entry(session.to_owned()).or_default();
        times.retain(|t| now.saturating_duration_since(*t) < Duration::from_secs(5));
        if times.len() >= 4 {
            return Err(RATE_LIMITED);
        }
        times.push_back(now);
        state
            .completed
            .iter()
            .rev()
            .find(|r| r.session_id == session && r.peer_id == peer && r.transfer_id == id)
            .cloned()
            .ok_or(UNKNOWN)
    }
}

struct Target {
    path: PathBuf,
    select: bool,
    _locks: Vec<File>,
}

impl CompletedReceive {
    fn target(&self, protected: &[PathBuf]) -> Result<Target, FileError> {
        let drive = fixed_drive_root(&self.dir_path)?;
        let mut locks = self
            .dir_path
            .ancestors()
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .map(lock_directory)
            .collect::<Result<Vec<_>, _>>()?;
        let actual = final_path(locks.last().ok_or(DESTINATION)?)?;
        if fixed_drive_root(&actual)? != drive || folded(&actual) != folded(&self.final_dir_path) {
            return Err(DESTINATION.into());
        }
        check_protected(&self.dir_path, &actual, &locks, protected)?;
        let name = sanitize_transfer_filename(&self.saved_name).map_err(|_| DESTINATION)?;
        let path = self.final_dir_path.join(name);
        match OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES.0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0 | FILE_FLAG_BACKUP_SEMANTICS.0)
            .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0)
            .open(&path)
        {
            Ok(file) => {
                if !file.metadata().map_err(|_| DESTINATION)?.is_file() {
                    return Err(DESTINATION.into());
                }
                verify_partial_in_dir(&file, &self.final_dir_path)?;
                locks.push(file);
                Ok(Target {
                    path,
                    select: true,
                    _locks: locks,
                })
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Target {
                path: self.final_dir_path.clone(),
                select: false,
                _locks: locks,
            }),
            Err(_) => Err(DESTINATION.into()),
        }
    }
}

fn command_line(exe: &str, target: &str, select: bool) -> Result<String, &'static str> {
    if exe
        .chars()
        .chain(target.chars())
        .any(|c| c == '"' || c.is_control())
    {
        return Err(DESTINATION);
    }
    Ok(if select {
        format!("\"{exe}\" /select,\"{target}\"")
    } else {
        format!("\"{exe}\" \"{target}\"")
    })
}

fn launch(
    token: HANDLE,
    target: &Target,
    check: impl FnOnce() -> Result<(), &'static str>,
) -> Result<(), &'static str> {
    let dir = known_folder(&FOLDERID_Windows, None, "known_windows").map_err(|_| OPEN_FAILED)?;
    let exe = dir.join("explorer.exe");
    if !exe.is_absolute()
        || !fs::symlink_metadata(&exe).is_ok_and(|m| m.is_file() && !is_reparse_meta(&m))
    {
        return Err(OPEN_FAILED);
    }
    let exe = exe.to_str().ok_or(OPEN_FAILED)?;
    let mut command: Vec<u16> =
        command_line(exe, target.path.to_str().ok_or(DESTINATION)?, target.select)?
            .encode_utf16()
            .chain([0])
            .collect();
    let mut desktop: Vec<u16> = r"winsta0\default".encode_utf16().chain([0]).collect();
    let start = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        lpDesktop: PWSTR(desktop.as_mut_ptr()),
        ..Default::default()
    };
    let mut info = PROCESS_INFORMATION::default();
    let mut env = std::ptr::null_mut();
    // SAFETY: The actor, mutable buffers and pinned paths outlive creation.
    // Explorer inherits no handles and runs independently of the worker.
    unsafe {
        CreateEnvironmentBlock(&mut env, token, false).map_err(|_| OPEN_FAILED)?;
        let result = check().and_then(|()| {
            CreateProcessAsUserW(
                token,
                &HSTRING::from(exe),
                PWSTR(command.as_mut_ptr()),
                None,
                None,
                false,
                explorer_creation_flags(),
                Some(env),
                &HSTRING::from(dir.as_os_str()),
                &start,
                &mut info,
            )
            .map_err(|_| OPEN_FAILED)
        });
        let _ = DestroyEnvironmentBlock(env);
        result?;
        drop(OwnedHandle::from_raw_handle(info.hProcess.0));
        drop(OwnedHandle::from_raw_handle(info.hThread.0));
    }
    Ok(())
}

fn reveal(
    record: CompletedReceive,
    shared: &SessionShared,
    snapshot: &watch::Receiver<Arc<SessionSnapshot>>,
) -> Result<(), &'static str> {
    let permitted = || snapshot.has_changed().is_ok() && receive_permitted(shared, snapshot);
    if !permitted() {
        return Err(DESKTOP);
    }
    let actor = FileActor::query_active_console_user().map_err(|_| USER)?;
    let sid = actor.user_sid().map_err(|_| USER)?.ok_or(USER)?;
    if record.user_sid.as_ref() != Some(&sid) {
        return Err(USER);
    }
    let protected = protected_paths(actor.token_handle()).map_err(|_| DESTINATION)?;
    let target = actor
        .with_context(|| record.target(&protected))
        .map_err(|_| DESTINATION)?;
    launch(actor.token_handle().ok_or(USER)?, &target, || {
        if crate::caller::active_user_sid().as_ref() != Some(&sid)
            || crate::current_session() != Some(crate::query_active_console_session_id())
        {
            return Err(USER);
        }
        if !permitted()
            || !shared
                .file_registry()
                .lock()
                .completed
                .iter()
                .any(|r| r.instance_id == record.instance_id)
        {
            return Err(DESKTOP);
        }
        Ok(())
    })
}

pub(in crate::host_worker) fn handle_reveal_received_file(
    transfer_id: String,
    shared: Arc<SessionShared>,
    snapshot: watch::Receiver<Arc<SessionSnapshot>>,
    responses: mpsc::Sender<WireMessage>,
) {
    // The reader already checked the negotiated extension and desktop. Admit
    // in order, before teardown can race a delayed task and restore its bucket.
    let record = shared.file_registry().lookup_reveal(
        &shared.session_id,
        &shared.peer.peer_id,
        &transfer_id,
        Instant::now(),
    );
    if matches!(record, Err(RATE_LIMITED)) {
        let _ = responses.try_send(WireMessage::RevealReceivedFileResult {
            transfer_id,
            ok: false,
            reason: Some(RATE_LIMITED.into()),
        });
        return;
    }
    tokio::spawn(async move {
        let result = async {
            if !shared.has_ext(EXT_REMOTE_FILE_REVEAL) || !receive_permitted(&shared, &snapshot) {
                return Err(DESKTOP);
            }
            let record = record?;
            tokio::task::spawn_blocking(move || reveal(record, &shared, &snapshot))
                .await
                .map_err(|_| OPEN_FAILED)?
        }
        .await;
        let _ = send_control(
            &responses,
            WireMessage::RevealReceivedFileResult {
                transfer_id,
                ok: result.is_ok(),
                reason: result
                    .err()
                    .map(|e| transfer_reason::reveal_from_local(e).into()),
            },
        )
        .await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explorer_breaks_away_with_unicode_environment() {
        let flags = explorer_creation_flags();
        assert!(flags.contains(CREATE_BREAKAWAY_FROM_JOB));
        assert!(flags.contains(CREATE_UNICODE_ENVIRONMENT));
    }

    fn complete(
        reg: &FileTransferRegistry,
        session: &str,
        id: &str,
        cancel: bool,
    ) -> CompletedReceive {
        let peer = super::super::tests::sample_peer();
        let registered = reg
            .register(session, &peer, id.into(), Zeroizing::new("test".into()))
            .unwrap();
        let instance_id = registered.slot.instance_id;
        reg.begin_commit(session, id, instance_id).unwrap();
        let record = CompletedReceive {
            instance_id,
            session_id: session.into(),
            peer_id: peer.peer_id,
            transfer_id: id.into(),
            dir_path: PathBuf::new(),
            final_dir_path: PathBuf::new(),
            saved_name: "file.txt".into(),
            user_sid: None,
        };
        if cancel {
            reg.cancel_session(session);
        }
        reg.record_completed(record.clone());
        record
    }

    #[test]
    fn records_are_bounded_session_and_peer_bound_and_revocable() {
        let reg = FileTransferRegistry::new();
        for i in 0..65 {
            complete(&reg, "s", &i.to_string(), false);
        }
        let now = Instant::now();
        assert_eq!(reg.lock().completed.len(), 64);
        let lookup = |s, p, id| reg.lookup_reveal(s, p, id, now).map(|_| ());
        assert_eq!(lookup("s", "viewer-peer", "0"), Err(UNKNOWN));
        assert_eq!(lookup("x", "viewer-peer", "64"), Err(UNKNOWN));
        assert_eq!(lookup("s", "other", "64"), Err(UNKNOWN));
        assert_eq!(lookup("s", "viewer-peer", "64"), Ok(()));
        assert_eq!(lookup("s", "viewer-peer", "64"), Ok(()));
        assert_eq!(lookup("s", "viewer-peer", "64"), Err(RATE_LIMITED));
        assert!(reg
            .lookup_reveal("s", "viewer-peer", "64", now + Duration::from_secs(5))
            .is_ok());
        complete(&reg, "x", "other", false);
        complete(&reg, "s", "late", true);
        assert_eq!(reg.lock().completed.len(), 1);
        assert!(!reg.lock().reveal_times.contains_key("s"));
        assert_eq!(lookup("x", "viewer-peer", "other"), Ok(()));
        reg.cancel_all();
        assert!(reg.lock().completed.is_empty());
        assert!(reg.lock().reveal_times.is_empty());
    }

    #[test]
    fn reverify_file_or_missing_leaf_and_reject_substitution() {
        let (root, actor) = super::super::tests::temp_actor("reveal");
        let downloads = VerifiedDownloads::open(actor).unwrap();
        let mut record = complete(&FileTransferRegistry::new(), "s", "t", false);
        record.dir_path = downloads.dir_path.clone();
        record.final_dir_path = downloads.final_dir_path.clone();
        let path = record.final_dir_path.join(&record.saved_name);
        fs::write(&path, b"data").unwrap();
        let target = record.target(&[]).unwrap();
        assert!(target.select);
        assert_eq!(target.path, path);
        drop(target);
        fs::remove_file(&path).unwrap();
        let target = record.target(&[]).unwrap();
        assert!(!target.select);
        assert_eq!(target.path, record.final_dir_path);
        drop(target);
        assert!(record.target(std::slice::from_ref(&root)).is_err());
        fs::create_dir(&path).unwrap();
        assert!(record.target(&[]).is_err());
        record.saved_name = "../escape".into();
        assert!(record.target(&[]).is_err());
        record.saved_name = "missing.txt".into();
        record.final_dir_path = root.clone();
        assert!(record.target(&[]).is_err());
        drop(downloads);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn explorer_quotes_single_argument_and_rejects_injection() {
        let exe = r"C:\Windows\explorer.exe";
        assert_eq!(
            command_line(exe, r"C:\My Files\a.txt", true).unwrap(),
            r#""C:\Windows\explorer.exe" /select,"C:\My Files\a.txt""#
        );
        assert_eq!(
            command_line(exe, r"C:\My Files", false).unwrap(),
            r#""C:\Windows\explorer.exe" "C:\My Files""#
        );
        for bad in ["a\"b", "a\nb", "a\0b", "\x7f"] {
            assert!(command_line(exe, bad, true).is_err());
            assert!(command_line(exe, bad, false).is_err());
        }
    }
}

//! Reveal only verified downloads owned by this live session and console user.
use super::*;
use crate::host_worker::clipboard::ClipboardWorker;
use std::{
    os::windows::io::FromRawHandle,
    sync::atomic::{AtomicBool, Ordering},
};
use tailnet_desk_protocol::{
    transfer_reason::{
        BUSY, COPY_FAILED, DESKTOP, DESTINATION, DROP_FAILED, FILE_MISSING, NOT_DROPPED,
        OPEN_FAILED, RATE_LIMITED, UNKNOWN, USER,
    },
    ServiceReceiveNotice, EXT_REMOTE_FILE_HANDOFF, EXT_REMOTE_FILE_REVEAL,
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

const MAX_COMPLETED_RECEIVES: usize = 64;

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
        Ok(self.owner_identity()?.map(|(sid, _)| sid))
    }

    pub(super) fn owner_identity(&self) -> Result<Option<(String, u32)>, FileError> {
        let Some(token) = self.token_handle() else {
            return Ok(None);
        };
        let session = crate::current_session().ok_or(USER)?;
        let mut check = crate::helper::console_user::Check::new("file_owner", session);
        Ok(Some((check.inspect(token)?.sid, session)))
    }
}

impl FileTransferRegistry {
    pub(crate) fn recent_receives(&self) -> Vec<WorkerReceive> {
        let mut state = self.lock();
        if state.recent_receives.is_empty() {
            return Vec::new();
        }
        state.receives_at(Instant::now(), crate::query_active_console_session_id())
    }

    pub(super) fn record_completed(
        &self,
        record: CompletedReceive,
        windows_session: Option<u32>,
        size_bytes: u64,
    ) {
        let mut state = self.lock();
        // A sealed rename may finish after session teardown. Never restore its authority.
        let Some(entry) = state.active.get_mut(&record.transfer_id).filter(|p| {
            p.instance_id == record.instance_id
                && p.sealed
                && !p.recorded
                && !p.session_ended
                && p.session_id == record.session_id
                && p.peer_id == record.peer_id
        }) else {
            return;
        };
        entry.recorded = true;
        if let (Some(user_sid), Some(session)) = (
            record.user_sid.as_ref().filter(|sid| !sid.is_empty()),
            windows_session.filter(|&id| id != 0 && id != u32::MAX),
        ) {
            // These are an in-memory handoff to the same Windows recipient,
            // not a history shared by successive users of this worker.
            if state.recent_receives.back().is_some_and(|(_, last)| {
                last.windows_session != session || last.user_sid != *user_sid
            }) {
                state.recent_receives.clear();
            }
            let tick = crate::host_worker::hotkey::ticks();
            let notice = WorkerReceive {
                user_sid: user_sid.clone(),
                windows_session: session,
                id: random_hex_128(),
                saved_name: record.saved_name.clone(),
                size_bytes,
                expires_at_tick: Some(tick.wrapping_add(ServiceReceiveNotice::LIFETIME_MS)),
            };
            if state.recent_receives.len() == ServiceReceiveNotice::MAX_RECENT {
                state.recent_receives.pop_front();
            }
            state.recent_receives.push_back((Instant::now(), notice));
        }
        if state.completed.len() == MAX_COMPLETED_RECEIVES {
            let oldest = state.completed[0].instance_id;
            if state
                .copying
                .as_ref()
                .is_some_and(|(owner, _)| owner.instance_id == oldest)
            {
                state.cancel_copy(None);
            }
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

impl RegistryState {
    fn receives_at(&mut self, now: Instant, console: u32) -> Vec<WorkerReceive> {
        let lifetime = Duration::from_millis(ServiceReceiveNotice::LIFETIME_MS.into());
        self.recent_receives
            .retain(|(at, _)| now.saturating_duration_since(*at) < lifetime);
        if console == 0 || console == u32::MAX {
            return Vec::new();
        }
        // A transient lack of console is not a user change. A different
        // console is final; the service also checks the caller's SID and epoch.
        if self
            .recent_receives
            .back()
            .is_some_and(|(_, item)| item.windows_session != console)
        {
            self.recent_receives.clear();
        }
        self.recent_receives
            .iter()
            .map(|(_, notice)| notice.clone())
            .collect()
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

/// Run `act` on the verified file as its owner. Call the given check again right before acting.
fn with_target<T>(
    record: CompletedReceive,
    shared: &SessionShared,
    snapshot: &watch::Receiver<Arc<SessionSnapshot>>,
    generation: u64,
    act: impl FnOnce(
        &FileActor,
        &Target,
        &dyn Fn() -> Result<(), &'static str>,
    ) -> Result<T, &'static str>,
) -> Result<T, &'static str> {
    let permitted = || {
        shared.privacy.permits(generation)
            && snapshot.has_changed().is_ok()
            && receive_permitted(shared, snapshot)
    };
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
    act(&actor, &target, &|| {
        if crate::caller::active_user_sid().as_ref() != Some(&sid)
            || crate::current_session() != Some(crate::query_active_console_session_id())
        {
            return Err(USER);
        }
        if shared.live_file_policy().is_none()
            || !permitted()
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

fn reveal(
    record: CompletedReceive,
    shared: &SessionShared,
    snapshot: &watch::Receiver<Arc<SessionSnapshot>>,
    generation: u64,
) -> Result<(), &'static str> {
    with_target(
        record,
        shared,
        snapshot,
        generation,
        |actor, target, check| launch(actor.token_handle().ok_or(USER)?, target, check),
    )
}

#[derive(Clone, Copy)]
pub(in crate::host_worker) enum HandOff {
    CopyPath,
    /// A physical position on a monitor the viewer is watching.
    Drop {
        x: i32,
        y: i32,
    },
}

/// The pointer is shared, so only one drop may drive it at a time.
static DROPPING: AtomicBool = AtomicBool::new(false);
struct Dropping;

impl Dropping {
    fn claim() -> Result<Self, &'static str> {
        DROPPING
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| Self)
            .map_err(|_| BUSY)
    }
}

impl Drop for Dropping {
    fn drop(&mut self) {
        DROPPING.store(false, Ordering::Release);
    }
}

fn plain(path: &Path) -> Result<String, &'static str> {
    let text = path.to_str().ok_or(DESTINATION)?;
    Ok(text.strip_prefix(r"\\?\").unwrap_or(text).to_owned())
}

async fn hand_off(
    record: CompletedReceive,
    action: HandOff,
    shared: Arc<SessionShared>,
    snapshot: watch::Receiver<Arc<SessionSnapshot>>,
    clipboard: Arc<ClipboardWorker>,
    generation: u64,
    copy: Option<(u64, PathCopy)>,
) -> Result<(), &'static str> {
    let path = tokio::task::spawn_blocking(move || {
        with_target(
            record,
            &shared,
            &snapshot,
            generation,
            |actor, target, check| {
                if !target.select {
                    return Err(FILE_MISSING);
                }
                let path = plain(&target.path)?;
                let HandOff::Drop { x, y } = action else {
                    check()?;
                    return Ok(Some(path));
                };
                let _slot = Dropping::claim()?;
                let token = actor.console_token().ok_or(USER)?;
                check()?;
                match crate::user_picker::drop_as_user(token, path, x, y) {
                    Ok(true) => Ok(None),
                    Ok(false) => Err(NOT_DROPPED),
                    Err(_) => Err(DROP_FAILED),
                }
            },
        )
    })
    .await
    .map_err(|_| DROP_FAILED)??;
    if let Some(path) = path {
        // The clipboard thread checks this epoch again, so a lock or pause in between wins.
        let (epoch, copy) = copy.ok_or(COPY_FAILED)?;
        if !clipboard.write_received_file_path(epoch, path, copy).await {
            return Err(COPY_FAILED);
        }
    }
    Ok(())
}

struct ReceivedFileReply {
    reply: mpsc::OwnedPermit<WireMessage>,
    record: Result<CompletedReceive, &'static str>,
}

// Reserve space before starting any shell work. Recheck permission after
// waiting, and answer lookup failures on the reader without spawning a task.
async fn admit_received_file(
    shared: &SessionShared,
    snapshot: &watch::Receiver<Arc<SessionSnapshot>>,
    generation: u64,
    extension: &str,
    transfer_id: &str,
    responses: mpsc::Sender<WireMessage>,
) -> Result<ReceivedFileReply, String> {
    // Admit in stream order, before teardown can race a task and restore its bucket.
    let mut record = shared.file_registry().lookup_reveal(
        &shared.session_id,
        &shared.peer.peer_id,
        transfer_id,
        Instant::now(),
    );
    let reply = responses
        .reserve_owned()
        .await
        .map_err(|_| "Session ended")?;
    if !shared.has_ext(extension)
        || !shared.privacy.permits(generation)
        || shared.is_held()
        || !receive_permitted(shared, snapshot)
        || (record.is_ok() && shared.live_file_policy().is_none())
    {
        record = Err(DESKTOP);
    }
    Ok(ReceivedFileReply { reply, record })
}

pub(in crate::host_worker) async fn handle_hand_off(
    transfer_id: String,
    action: HandOff,
    shared: Arc<SessionShared>,
    snapshot: watch::Receiver<Arc<SessionSnapshot>>,
    responses: mpsc::Sender<WireMessage>,
    clipboard: Arc<ClipboardWorker>,
    generation: u64,
) -> Result<(), String> {
    // Capture the user's clipboard before either the reply queue or local file I/O can wait.
    let baseline = matches!(action, HandOff::CopyPath)
        .then(|| (shared.clipboard_epoch(), clipboard_sequence()));
    let ReceivedFileReply { reply, record } = admit_received_file(
        &shared,
        &snapshot,
        generation,
        EXT_REMOTE_FILE_HANDOFF,
        &transfer_id,
        responses,
    )
    .await?;
    let answer =
        |transfer_id, result: Result<(), &'static str>| WireMessage::HandOffReceivedFileResult {
            transfer_id,
            ok: result.is_ok(),
            reason: result.err().map(Into::into),
        };
    match record {
        Err(reason) => {
            reply.send(answer(transfer_id, Err(reason)));
        }
        Ok(record) => {
            let copy = if let Some((epoch, sequence)) = baseline {
                let Some(copy) = shared
                    .file_registry()
                    .hand_off_copy(record.instance_id, sequence)
                else {
                    reply.send(answer(transfer_id, Err(COPY_FAILED)));
                    return Ok(());
                };
                Some((epoch, copy))
            } else {
                None
            };
            tokio::spawn(async move {
                let result = hand_off(
                    record, action, shared, snapshot, clipboard, generation, copy,
                )
                .await;
                reply.send(answer(transfer_id, result));
            });
        }
    }
    Ok(())
}

pub(in crate::host_worker) async fn handle_reveal_received_file(
    transfer_id: String,
    shared: Arc<SessionShared>,
    snapshot: watch::Receiver<Arc<SessionSnapshot>>,
    responses: mpsc::Sender<WireMessage>,
    generation: u64,
) -> Result<(), String> {
    let ReceivedFileReply { reply, record } = admit_received_file(
        &shared,
        &snapshot,
        generation,
        EXT_REMOTE_FILE_REVEAL,
        &transfer_id,
        responses,
    )
    .await?;
    let answer =
        |transfer_id, result: Result<(), &'static str>| WireMessage::RevealReceivedFileResult {
            transfer_id,
            ok: result.is_ok(),
            reason: result
                .err()
                .map(|e| transfer_reason::reveal_from_local(e).into()),
        };
    match record {
        Err(reason) => {
            reply.send(answer(transfer_id, Err(reason)));
        }
        Ok(record) => {
            tokio::spawn(async move {
                let result = tokio::task::spawn_blocking(move || {
                    reveal(record, &shared, &snapshot, generation)
                })
                .await
                .unwrap_or(Err(OPEN_FAILED));
                reply.send(answer(transfer_id, result));
            });
        }
    }
    Ok(())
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

    #[test]
    fn one_drop_at_a_time_and_plain_paths() {
        let slot = Dropping::claim().unwrap();
        assert_eq!(Dropping::claim().err(), Some(BUSY));
        drop(slot);
        assert!(Dropping::claim().is_ok());
        assert_eq!(plain(Path::new(r"\\?\C:\a b.txt")).unwrap(), r"C:\a b.txt");
        assert_eq!(plain(Path::new(r"C:\a.txt")).unwrap(), r"C:\a.txt");
    }

    fn pending(
        reg: &FileTransferRegistry,
        session: &str,
        id: &str,
    ) -> (RegisteredTransfer, CompletedReceive) {
        let peer = super::super::tests::sample_peer();
        let registered = reg
            .register(session, &peer, id.into(), Zeroizing::new("test".into()))
            .unwrap();
        let instance_id = registered.slot.instance_id;
        let record = CompletedReceive {
            instance_id,
            session_id: session.into(),
            peer_id: peer.peer_id,
            transfer_id: id.into(),
            dir_path: PathBuf::new(),
            final_dir_path: PathBuf::new(),
            saved_name: "file.txt".into(),
            user_sid: Some("test-owner".into()),
        };
        (registered, record)
    }

    fn complete(
        reg: &FileTransferRegistry,
        session: &str,
        id: &str,
        cancel: bool,
    ) -> CompletedReceive {
        let (_slot, mut record) = pending(reg, session, id);
        record.user_sid = None;
        reg.begin_commit(session, id, record.instance_id).unwrap();
        if cancel {
            reg.end_session(session);
        }
        reg.record_completed(record.clone(), None, 0);
        record
    }

    #[test]
    fn service_receive_notice_bounded_repeated_poll_and_reused_id() {
        let reg = FileTransferRegistry::new();
        for size in 0..18 {
            let (_slot, record) = pending(&reg, "s", "remote");
            reg.begin_commit("s", "remote", record.instance_id).unwrap();
            reg.record_completed(record.clone(), Some(7), size);
            reg.record_completed(record, Some(7), size);
        }
        let mut state = reg.lock();
        let now = Instant::now();
        let notices = state.receives_at(now, 7);
        assert!(notices == state.receives_at(now + Duration::from_secs(20), 7));
        assert!(notices.iter().map(|n| n.size_bytes).eq(2..18));
        for (i, n) in notices.iter().enumerate() {
            assert!(n.user_sid == "test-owner" && n.windows_session == 7);
            assert!(n.saved_name == "file.txt" && n.id != "remote");
            assert!(notices[..i].iter().all(|other| other.id != n.id));
        }
    }

    #[test]
    fn service_receive_notice_ttl_and_disconnect_grant_no_reopen_authority() {
        let reg = FileTransferRegistry::new();
        let (_slot, record) = pending(&reg, "s", "t");
        reg.begin_commit("s", "t", record.instance_id).unwrap();
        reg.record_completed(record, Some(7), 0);
        reg.end_session("s");
        let notices = reg.lock().receives_at(Instant::now(), 7);
        assert_eq!(notices.len(), 1);
        for id in ["t", notices[0].id.as_str()] {
            assert_eq!(
                reg.lookup_reveal("s", "viewer-peer", id, Instant::now())
                    .err(),
                Some(UNKNOWN)
            );
        }
        let mut state = reg.lock();
        let expiry = state.recent_receives[0].0 + Duration::from_secs(300);
        assert!(state.receives_at(expiry - Duration::from_nanos(1), 7) == notices);
        assert!(state.receives_at(expiry, 7).is_empty());
    }

    #[test]
    fn service_receive_notice_never_follows_a_console_or_recipient_change() {
        let reg = FileTransferRegistry::new();
        let save = |owner: &str, size| {
            let (_slot, mut record) = pending(&reg, "s", "file");
            record.user_sid = Some(owner.into());
            reg.begin_commit("s", "file", record.instance_id).unwrap();
            reg.record_completed(record, Some(7), size);
        };
        let poll = |console| reg.lock().receives_at(Instant::now(), console);
        save("first", 1);
        assert!(poll(u32::MAX).is_empty());
        assert_eq!(poll(7)[0].size_bytes, 1);
        save("second", 2);
        assert!(poll(7).iter().map(|item| item.size_bytes).eq([2]));
        assert!(poll(8).is_empty());
        assert!(poll(7).is_empty());
    }

    #[test]
    fn service_receive_notice_no_partial_wrong_session_or_late_save() {
        let reg = FileTransferRegistry::new();
        let (_slot, record) = pending(&reg, "s", "t");
        reg.record_completed(record.clone(), Some(7), 42);
        reg.begin_commit("s", "t", record.instance_id).unwrap();
        let mut wrong = record.clone();
        wrong.session_id = "other".into();
        reg.record_completed(wrong, Some(7), 42);
        assert!(reg.lock().completed.is_empty());
        reg.end_session("s");
        reg.record_completed(record, Some(7), 42);
        assert!(reg.lock().receives_at(Instant::now(), 7).is_empty());
    }

    #[test]
    fn service_receive_notice_requires_console_owner_and_windows_session() {
        let reg = FileTransferRegistry::new();
        for session in [None, Some(0), Some(u32::MAX), Some(7)] {
            let (_slot, mut record) = pending(&reg, "s", "t");
            reg.begin_commit("s", "t", record.instance_id).unwrap();
            if session == Some(7) {
                record.user_sid = None;
            }
            reg.record_completed(record, session, 42);
        }
        assert!(reg.lock().recent_receives.is_empty());
    }

    #[tokio::test]
    async fn peer_tag_policy_reveal_and_handoff_recheck_access_after_queue_wait() {
        use crate::{desktop::SIMULATED_DESKTOP, host_worker::tests::set_cap};
        use tailnet_desk_protocol::{AuthMode, PeerTagPolicy};

        let old = SIMULATED_DESKTOP.replace(Some(DesktopKind::Default));
        for extension in [EXT_REMOTE_FILE_REVEAL, EXT_REMOTE_FILE_HANDOFF] {
            let (dir, state, shared) = super::super::tests::file_session(AuthMode::UnattendedPin);
            let registry = shared.file_registry();
            complete(&registry, &shared.session_id, "file", false);
            let (_layout, snapshot) =
                watch::channel(Arc::new(SessionSnapshot::initial(vec![], false)));
            let (tx, mut rx) = mpsc::channel(1);
            let admit = || {
                admit_received_file(
                    &shared,
                    &snapshot,
                    shared.privacy.generation(),
                    extension,
                    "file",
                    tx.clone(),
                )
            };
            assert!(admit().await.unwrap().record.is_ok());
            tx.try_send(WireMessage::Pong { timestamp_ms: 1 }).unwrap();
            let queued = admit();
            tokio::pin!(queued);
            tokio::select! {
                biased;
                _ = &mut queued => panic!("the reply queue is full"),
                _ = std::future::ready(()) => {}
            }
            set_cap(&state, &shared.peer, true);
            rx.try_recv().unwrap();
            assert!(matches!(queued.await.unwrap().record, Err(DESKTOP)));
            set_cap(&state, &shared.peer, false);
            assert!(admit().await.unwrap().record.is_ok());

            // A block-only restriction needs an attested empty list, not a
            // successful transfer from before the last failed verification.
            assert!(state.record_peer_check(&shared, None, now_unix()));
            state
                .store
                .change_peer_tag_policy(&PeerTagPolicy {
                    network: shared.peer.tailnet_name.clone(),
                    dns_suffix: shared.peer.tag_dns_suffix().into(),
                    blocked_tags: vec!["tag:guest".into()],
                    ..Default::default()
                })
                .unwrap();
            assert!(matches!(admit().await.unwrap().record, Err(DESKTOP)));
            fs::remove_dir_all(dir).unwrap();
        }
        SIMULATED_DESKTOP.set(old);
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
    fn evicting_a_receive_withdraws_its_queued_path_but_keeps_the_file() {
        let reg = FileTransferRegistry::new();
        let (root, actor) = super::super::tests::temp_actor("expired-copy");
        let (slot, mut record) = pending(&reg, "s", "old");
        let instance = record.instance_id;
        let (mut part, _) = PartialFile::create(actor, &record.saved_name, 5).unwrap();
        part.append(0, b"saved").unwrap();
        part.verify(&format!("{:x}", Sha256::digest(b"saved")))
            .unwrap();
        record.dir_path = part.downloads.dir_path.clone();
        record.final_dir_path = part.downloads.final_dir_path.clone();
        record.saved_name = part
            .publish(&record.saved_name, || {
                reg.begin_commit("s", "old", instance)
                    .map_err(FileError::from)
            })
            .unwrap();
        let path = record.final_dir_path.join(&record.saved_name);
        reg.record_completed(record, None, 5);
        drop(slot);

        for i in 1..MAX_COMPLETED_RECEIVES {
            complete(&reg, "s", &i.to_string(), false);
        }
        let queued = reg.hand_off_copy(instance, 7).unwrap();
        assert!(queued.pending());
        complete(&reg, "s", "next", false);
        assert!(!queued.pending());
        assert_eq!(fs::read(path).unwrap(), b"saved");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn expired_hand_off_cannot_displace_the_new_path_after_id_reuse() {
        let reg = FileTransferRegistry::new();
        complete(&reg, "s", "file", false);
        for i in 1..MAX_COMPLETED_RECEIVES {
            complete(&reg, "s", &i.to_string(), false);
        }
        let (incoming, replacement) = pending(&reg, "s", "file");
        let waiting = reg
            .lookup_reveal("s", "viewer-peer", "file", Instant::now())
            .unwrap();

        // The incoming file finishes while the earlier request waits for a reply slot.
        reg.begin_commit("s", "file", replacement.instance_id)
            .unwrap();
        reg.record_completed(replacement, None, 0);
        let current = incoming.slot.into_reply(true);
        let grant = current.copy.as_ref().unwrap();
        assert!(reg.hand_off_copy(waiting.instance_id, 7).is_none());
        assert!(grant.pending());
        complete(&reg, "s", "next", false);
        assert!(grant.pending());
    }

    #[test]
    fn a_pause_keeps_sent_file_records_and_the_rate_limit() {
        let (shared, dir) = super::super::super::session::clipboard_fixture();
        let reg = shared.file_registry();
        let id = shared.session_id.clone();
        complete(&reg, &id, "sent", false);
        let now = Instant::now();
        let lookup = || {
            reg.lookup_reveal(&id, "viewer-peer", "sent", now)
                .map(|_| ())
        };
        assert_eq!(lookup(), Ok(()));
        // The lock screen or a UAC prompt, then view-only.
        shared.observe_file_desktop(tailnet_desk_protocol::DesktopKind::Winlogon);
        shared.cancel_all_file_transfers();
        for _ in 0..3 {
            assert_eq!(lookup(), Ok(()));
        }
        assert_eq!(lookup(), Err(RATE_LIMITED));
        fs::remove_dir_all(dir).unwrap();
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

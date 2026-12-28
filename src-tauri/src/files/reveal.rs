//! Session-bound viewer requests and desktop host reveal handling.
use super::*;
use tailnet_desk_protocol::{
    transfer_reason::{
        BUSY, COPY_FAILED, DESKTOP, DESTINATION, DROP_FAILED, FILE_MISSING, NOT_DROPPED,
        RATE_LIMITED, UNKNOWN,
    },
    FileHandOff, EXT_REMOTE_FILE_HANDOFF, EXT_REMOTE_FILE_REVEAL,
};

const EXPIRED: &str = "Remote transfer expired";

/// Both requests wait in one map. The prefix keeps a reveal and a hand-off of the same file apart.
enum Ask {
    Reveal,
    HandOff(FileHandOff),
}

impl Ask {
    fn key(&self, id: &str) -> String {
        match self {
            Self::Reveal => id.to_owned(),
            Self::HandOff(_) => format!("handoff:{id}"),
        }
    }
}

struct PendingReveal {
    transfers: Transfers,
    key: (String, String),
    rx: oneshot::Receiver<Result<(), &'static str>>,
}

impl Drop for PendingReveal {
    fn drop(&mut self) {
        let mut registry = self.transfers.0.lock().unwrap_or_else(|e| e.into_inner());
        self.rx.close();
        // A response or teardown may already have freed this key for a new request.
        if registry
            .remote_reveals
            .get(&self.key)
            .is_some_and(oneshot::Sender::is_closed)
        {
            registry.remote_reveals.remove(&self.key);
        }
    }
}

impl Transfers {
    pub(super) fn resolve_reveal(
        &self,
        session: &str,
        id: String,
        ok: bool,
        reason: Option<&str>,
    ) -> R<()> {
        self.resolve(
            session,
            id,
            ok.then_some(())
                .ok_or_else(|| transfer_reason::reveal_from_wire(reason)),
        )
    }

    pub(super) fn resolve_hand_off(
        &self,
        session: &str,
        id: &str,
        ok: bool,
        reason: Option<&str>,
    ) -> R<()> {
        self.resolve(
            session,
            format!("handoff:{id}"),
            ok.then_some(())
                .ok_or_else(|| transfer_reason::hand_off_from_wire(reason)),
        )
    }

    fn resolve(&self, session: &str, key: String, result: Result<(), &'static str>) -> R<()> {
        let mut registry = self.0.lock().map_err(|_| "Transfers unavailable")?;
        if let Some(reply) = registry.remote_reveals.remove(&(session.into(), key)) {
            let _ = reply.send(result);
        }
        Ok(())
    }
}

pub(super) async fn request(
    state: &AppState,
    label: &str,
    session_id: String,
    transfer_id: String,
) -> R<bool> {
    ask(state, label, session_id, transfer_id, Ask::Reveal).await
}

pub(super) async fn hand_off(
    state: &AppState,
    label: &str,
    session_id: String,
    transfer_id: String,
    action: FileHandOff,
) -> R<bool> {
    ask(state, label, session_id, transfer_id, Ask::HandOff(action)).await
}

async fn ask(
    state: &AppState,
    label: &str,
    session_id: String,
    transfer_id: String,
    ask: Ask,
) -> R<bool> {
    let (extension, outdated, busy, late, limit) = match ask {
        Ask::Reveal => (
            EXT_REMOTE_FILE_REVEAL,
            "Remote folder reveal requires host update",
            "Remote folder open already pending",
            "Remote folder open timed out",
            5,
        ),
        // A drop waits for the window under the pointer, on top of starting its helper.
        Ask::HandOff(_) => (
            EXT_REMOTE_FILE_HANDOFF,
            "Remote file request requires host update",
            "Remote file request already pending",
            "Remote file request timed out",
            12,
        ),
    };
    let (tx, mut pending) = {
        let inner = state.lock()?;
        if label != "main" {
            inner.check_viewer(label, &session_id)?;
        }
        let session = inner.viewer(&session_id)?;
        if !session.info.capabilities.iter().any(|c| c == extension) {
            return Err(outdated.into());
        }
        if !permitted(session) {
            return Err(DESKTOP.into());
        }
        let tx = session
            .sender
            .as_ref()
            .filter(|tx| !tx.is_closed())
            .ok_or("Session unavailable")?
            .clone();
        let mut registry = state
            .transfers
            .0
            .lock()
            .map_err(|_| "Transfers unavailable")?;
        let entry = registry
            .history
            .reveal_entry(&session_id, &transfer_id, false)
            .ok_or(UNKNOWN)?;
        if entry.remote_expired(Some(&tx)) {
            return Err(EXPIRED.into());
        }
        let key = (session_id, ask.key(&transfer_id));
        let std::collections::hash_map::Entry::Vacant(slot) =
            registry.remote_reveals.entry(key.clone())
        else {
            return Err(busy.into());
        };
        let (reply, rx) = oneshot::channel();
        slot.insert(reply);
        (
            tx,
            PendingReveal {
                transfers: state.transfers.clone(),
                key,
                rx,
            },
        )
    };
    let copy = matches!(ask, Ask::HandOff(FileHandOff::CopyPath));
    let message = match ask {
        Ask::Reveal => WireMessage::RevealReceivedFile { transfer_id },
        Ask::HandOff(action) => WireMessage::HandOffReceivedFile {
            transfer_id,
            action,
        },
    };
    tokio::select! {
        biased;
        _ = &mut pending.rx => return Err("Session unavailable".into()),
        sent = send_control(&tx, message) => sent?,
    }
    let answer = timeout(Duration::from_secs(limit), &mut pending.rx).await;
    // A reply can already be in the oneshot when teardown cancels the other requests.
    let session_id = &pending.key.0;
    {
        let inner = state.lock()?;
        if label != "main" {
            inner.check_viewer(label, session_id)?;
        }
        let session = inner.viewer(session_id)?;
        if !same_link(&tx, session.sender.as_ref()) {
            return Err(EXPIRED.into());
        }
        if !permitted(session) {
            return Err(DESKTOP.into());
        }
    }
    answer
        .map_err(|_| late)?
        .map_err(|_| "Session unavailable")??;
    if copy {
        // The next remote paste must use that path, not an older local copy.
        crate::clipboard::note_remote_clipboard_override(state, session_id, &tx);
    }
    Ok(true)
}

impl Registry {
    fn admit_reveal(&mut self, session: &str, id: &str, now: Instant) -> R<Arc<history::Entry>> {
        // stop_session also fires during temporary view-only holds. Age out
        // buckets here so toggling control cannot reset the limit.
        self.reveal_times.retain(|_, times| {
            times.retain(|t| now.saturating_duration_since(*t) < Duration::from_secs(5));
            !times.is_empty()
        });
        let times = self.reveal_times.entry(session.to_owned()).or_default();
        if times.len() >= 4 {
            return Err(RATE_LIMITED.into());
        }
        times.push_back(now);
        self.history
            .reveal_entry(session, id, true)
            .cloned()
            .ok_or_else(|| UNKNOWN.into())
    }
}

/// The original receipt and its connection must both still be live.
fn host_guard<'a>(
    state: &'a AppState,
    store: &HostStore,
    entry: &Arc<history::Entry>,
    tx: &mpsc::Sender<WireMessage>,
    default_desktop: bool,
) -> R<(MutexGuard<'a, Inner>, MutexGuard<'a, Registry>)> {
    if !default_desktop || tx.is_closed() {
        return Err(DESKTOP.into());
    }
    let inner = state.lock()?;
    let host = inner
        .incoming
        .as_ref()
        .filter(|s| s.info.session_id == entry.session_id())
        .ok_or(DESKTOP)?;
    if !permitted(host)
        || host.info.uipi_blocked
        || host.host_view_only_cap
        || host
            .sender
            .as_ref()
            .is_none_or(|sender| !sender.same_channel(tx))
    {
        return Err(DESKTOP.into());
    }
    // A reveal or clipboard write may have waited in the blocking pool.
    // Re-read the protected host rules before touching the file or desktop.
    crate::host::check_live_host(
        store,
        host.peer.as_ref().ok_or(DESKTOP)?,
        host.host_auth_mode,
        host.info.view_only,
        &host.devices,
    )
    .map_err(|_| DESKTOP)?;
    let registry = state.transfers.0.lock().map_err(|_| BUSY)?;
    if !registry.history.retains(entry) {
        return Err(UNKNOWN.into());
    }
    Ok((inner, registry))
}

pub(crate) enum HandOff {
    CopyPath,
    /// A physical position on a monitor the viewer is watching.
    Drop(i32, i32),
}

/// The pointer is shared, so only one drop may drive it at a time.
static DROPPING: Mutex<()> = Mutex::new(());

pub(crate) fn handle_remote_hand_off(
    app: &AppHandle,
    session: &str,
    transfer_id: String,
    action: HandOff,
    responses: mpsc::Sender<WireMessage>,
) {
    let state = app.state::<AppState>().inner().clone();
    // Shares the reveal limit, and is admitted before dispatch for the same reason.
    let entry = state
        .transfers
        .0
        .lock()
        .map_err(|_| BUSY.to_owned())
        .and_then(|mut registry| registry.admit_reveal(session, &transfer_id, Instant::now()));
    let answer = |transfer_id, result: R<()>| WireMessage::HandOffReceivedFileResult {
        transfer_id,
        ok: result.is_ok(),
        reason: result
            .err()
            .map(|e| transfer_reason::hand_off_from_wire(Some(&e)).into()),
    };
    let entry = match entry {
        Ok(entry) => entry,
        Err(error) => {
            let _ = responses.try_send(answer(transfer_id, Err(error)));
            return;
        }
    };
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let tx = responses.clone();
        let result = blocking(move || {
            let store = crate::device_access::local_store(&app).map_err(|_| DESKTOP)?;
            let guard = || host_guard(&state, &store, &entry, &tx, interactive());
            drop(guard()?);
            let target = entry.target().map_err(|_| DESTINATION)?;
            if !target.select {
                return Err(FILE_MISSING.into());
            }
            match action {
                HandOff::CopyPath => {
                    let path = target.path.to_str().ok_or(COPY_FAILED)?;
                    drop(guard()?);
                    copy_guarded_path(
                        path,
                        || guard().ok(),
                        |text, allow| write_local_text(text, allow),
                    )
                    .map_err(|_| COPY_FAILED)?;
                }
                HandOff::Drop(x, y) => {
                    let _slot = DROPPING.try_lock().map_err(|_| BUSY)?;
                    drop(guard()?);
                    match tailnet_desk_service::file_drag::drop_at(&target.path, x, y) {
                        Ok(true) => {}
                        Ok(false) => return Err(NOT_DROPPED.into()),
                        Err(_) => return Err(DROP_FAILED.into()),
                    }
                }
            }
            Ok(())
        })
        .await;
        let _ = send_control(&responses, answer(transfer_id, result)).await;
    });
}

pub(crate) fn handle_remote_reveal(
    app: &AppHandle,
    session: &str,
    transfer_id: String,
    responses: mpsc::Sender<WireMessage>,
) {
    let state = app.state::<AppState>().inner().clone();
    // Admit before dispatch so a flood cannot fill the blocking pool.
    let entry = state
        .transfers
        .0
        .lock()
        .map_err(|_| transfer_reason::BUSY.to_owned())
        .and_then(|mut registry| registry.admit_reveal(session, &transfer_id, Instant::now()));
    let entry = match entry {
        Ok(entry) => entry,
        Err(error) => {
            let _ = responses.try_send(WireMessage::RevealReceivedFileResult {
                transfer_id,
                ok: false,
                reason: Some(transfer_reason::reveal_from_local(&error).into()),
            });
            return;
        }
    };
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let tx = responses.clone();
        let result = blocking(move || {
            let store = crate::device_access::local_store(&app).map_err(|_| DESKTOP)?;
            let guard = || host_guard(&state, &store, &entry, &tx, interactive());
            drop(guard()?);
            let target = entry.target().map_err(|_| DESTINATION)?;
            drop(guard()?);
            explorer(&target.path, target.select)
        })
        .await;
        let _ = send_control(
            &responses,
            WireMessage::RevealReceivedFileResult {
                transfer_id,
                ok: result.is_ok(),
                reason: result
                    .err()
                    .map(|e| transfer_reason::reveal_from_local(&e).into()),
            },
        )
        .await;
    });
}

#[cfg(test)]
mod tests {
    use super::super::tests::{pending, receiving, sender, tagged_file_peer};
    use super::*;

    fn viewer() -> (AppState, mpsc::Receiver<WireMessage>) {
        let (state, rx) = sender();
        let mut dto = pending().dto;
        dto.direction = "send";
        dto.session_id = "viewer".into();
        dto.state = "done";
        dto.is_host = false;
        let origin = {
            let mut inner = state.lock().unwrap();
            let session = inner.session("viewer").unwrap();
            session
                .info
                .capabilities
                .push(EXT_REMOTE_FILE_REVEAL.into());
            session.sender.as_ref().unwrap().downgrade()
        };
        state
            .transfers
            .0
            .lock()
            .unwrap()
            .history
            .push(dto, None, None, Some(origin));
        (state, rx)
    }

    #[tokio::test]
    async fn viewer_requires_live_authorized_session_and_known_upload() {
        let (state, rx) = viewer();
        let open = || request(&state, "main", "viewer".into(), "test".into());
        assert!(request(&state, "other", "viewer".into(), "test".into())
            .await
            .is_err());
        assert_eq!(
            request(&state, "main", "viewer".into(), "missing".into())
                .await
                .unwrap_err(),
            UNKNOWN
        );
        let change =
            |edit: fn(&mut Session)| edit(state.lock().unwrap().session("viewer").unwrap());
        change(|s| s.info.view_only = true);
        assert_eq!(open().await.unwrap_err(), DESKTOP);
        change(|s| {
            s.info.view_only = false;
            s.desktop_held.set(true);
        });
        assert_eq!(open().await.unwrap_err(), DESKTOP);
        change(|s| {
            s.desktop_held.set(false);
            s.info.active_desktop = DesktopKind::Winlogon;
        });
        assert_eq!(open().await.unwrap_err(), DESKTOP);
        change(|s| {
            s.info.active_desktop = DesktopKind::Default;
            s.info.state = "reconnecting".into();
        });
        assert_eq!(open().await.unwrap_err(), DESKTOP);
        change(|s| {
            s.info.state = "connected".into();
            s.info.capabilities.clear();
        });
        assert!(open().await.unwrap_err().contains("host update"));
        change(|s| s.info.capabilities.push(EXT_REMOTE_FILE_REVEAL.into()));
        drop(rx);
        assert!(open().await.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn reconnect_expires_only_old_uploads_and_keeps_their_history() {
        let (state, mut original_rx) = viewer();
        let (fresh, mut rx) = mpsc::channel(4);
        let original = {
            let mut inner = state.lock().unwrap();
            let session = inner.session("viewer").unwrap();
            session
                .info
                .capabilities
                .push(EXT_REMOTE_FILE_HANDOFF.into());
            session.sender.clone().unwrap()
        };
        // Temporary control holds also stop transfers, but do not replace the link.
        state.transfers.stop_session("viewer");
        let list = |tx| state.transfers.0.lock().unwrap().list("viewer", Some(tx));
        let mut saved = list(&original).pop().unwrap();
        assert!(!saved.remote_expired);
        {
            let mut inner = state.lock().unwrap();
            let session = inner.session("viewer").unwrap();
            session.suspend_viewer(1);
            session.sender = Some(fresh.clone());
            session.info.state = "connected".into();
        }
        // One old completion reached the worker after the new connection was installed.
        for (id, direction, tx) in [
            ("late", "send", &original),
            ("local", "receive", &original),
            ("fresh", "send", &fresh),
        ] {
            saved.transfer_id = id.into();
            saved.direction = direction;
            conclude(&state.transfers, tx, &mut saved, None, (None, None)).await;
        }
        let listed = list(&fresh);
        assert_eq!(
            listed
                .iter()
                .map(|r| (r.transfer_id.as_str(), r.remote_expired))
                .collect::<Vec<_>>(),
            [
                ("fresh", false),
                ("local", false),
                ("late", true),
                ("test", true)
            ]
        );
        let archived = serde_json::to_value(&listed[2]).unwrap();
        assert_eq!(archived["remoteExpired"].as_bool(), Some(true));
        let open = |id: &str| request(&state, "viewer-w0", "viewer".into(), id.into());
        let drop = FileHandOff::Drop {
            monitor_id: 1,
            norm_x: 10,
            norm_y: 20,
        };
        for id in ["test", "late"] {
            assert_eq!(open(id).await.unwrap_err(), EXPIRED);
            for action in [FileHandOff::CopyPath, drop] {
                let result = hand_off(&state, "viewer-w0", "viewer".into(), id.into(), action);
                assert_eq!(result.await.unwrap_err(), EXPIRED);
            }
        }
        assert!(original_rx.try_recv().is_err());
        assert!(rx.try_recv().is_err());
        let mut opened = Box::pin(open("fresh"));
        let message = tokio::select! {
            _ = &mut opened => panic!("no answer yet"),
            msg = rx.recv() => msg.unwrap(),
        };
        let WireMessage::RevealReceivedFile { transfer_id } = message else {
            panic!("missing fresh reveal");
        };
        assert_eq!(transfer_id, "fresh");
        state
            .transfers
            .resolve_reveal("viewer", transfer_id, true, None)
            .unwrap();
        assert_eq!(opened.await, Ok(true));
    }

    #[tokio::test(start_paused = true)]
    async fn reconnect_discards_already_buffered_remote_answers() {
        for action in [Ask::Reveal, Ask::HandOff(FileHandOff::CopyPath)] {
            let (state, mut rx) = viewer();
            state
                .lock()
                .unwrap()
                .session("viewer")
                .unwrap()
                .info
                .capabilities
                .push(EXT_REMOTE_FILE_HANDOFF.into());
            let mut reply = Box::pin(ask(&state, "main", "viewer".into(), "test".into(), action));
            let request = tokio::select! {
                _ = &mut reply => panic!("no answer yet"),
                msg = rx.recv() => msg.unwrap(),
            };
            match request {
                WireMessage::RevealReceivedFile { transfer_id } => state
                    .transfers
                    .resolve_reveal("viewer", transfer_id, false, Some(UNKNOWN))
                    .unwrap(),
                WireMessage::HandOffReceivedFile { transfer_id, .. } => state
                    .transfers
                    .resolve_hand_off("viewer", &transfer_id, true, None)
                    .unwrap(),
                _ => panic!("unexpected request"),
            }
            state.transfers.stop_session("viewer");
            let (fresh, _rx) = mpsc::channel(1);
            state.lock().unwrap().session("viewer").unwrap().sender = Some(fresh);
            assert_eq!(reply.await.unwrap_err(), EXPIRED);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn pending_reveals_are_session_bound_sanitized_and_cleaned_up() {
        let (state, mut rx) = viewer();
        let open = || request(&state, "viewer-w0", "viewer".into(), "test".into());
        let count = || state.transfers.0.lock().unwrap().remote_reveals.len();
        for ok in [true, false] {
            let mut first = Box::pin(open());
            tokio::select! {
                _ = &mut first => panic!("no response yet"),
                msg = rx.recv() => assert_eq!(msg.unwrap(),WireMessage::RevealReceivedFile {transfer_id:"test".into()}),
            }
            assert!(open().await.unwrap_err().contains("pending"));
            state
                .transfers
                .resolve_reveal("other", "test".into(), ok, None)
                .unwrap();
            state.transfers.stop_session("other");
            assert_eq!(count(), 1);
            state
                .transfers
                .resolve_reveal("viewer", "test".into(), ok, Some(r"C:\secret"))
                .unwrap();
            assert_eq!(
                first.await,
                if ok {
                    Ok(true)
                } else {
                    Err(transfer_reason::OPEN_FAILED.into())
                }
            );
            assert_eq!(count(), 0);
        }
        assert_eq!(open().await.unwrap_err(), "Remote folder open timed out");
        assert_eq!(count(), 0);
        for stop in [false, true] {
            let mut current = Box::pin(open());
            tokio::select! {
                biased;
                _ = &mut current => panic!("no response yet"),
                _ = tokio::task::yield_now() => {}
            }
            assert_eq!(count(), 1);
            if stop {
                state.transfers.stop_session("viewer");
                assert!(current.await.is_err());
            } else {
                drop(current);
            }
            assert_eq!(count(), 0);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn hand_offs_need_their_own_capability_and_answer() {
        let (state, mut rx) = viewer();
        let ask = |action| hand_off(&state, "viewer-w0", "viewer".into(), "test".into(), action);
        assert!(ask(FileHandOff::CopyPath)
            .await
            .unwrap_err()
            .contains("host update"));
        state
            .lock()
            .unwrap()
            .session("viewer")
            .unwrap()
            .info
            .capabilities
            .push(EXT_REMOTE_FILE_HANDOFF.into());
        let action = FileHandOff::Drop {
            monitor_id: 1,
            norm_x: 5,
            norm_y: 6,
        };
        for (ok, reason, expected) in [
            (true, None, Ok(true)),
            (false, Some(NOT_DROPPED), Err(NOT_DROPPED.to_owned())),
            (false, Some(r"C:\secret"), Err(DROP_FAILED.to_owned())),
        ] {
            let mut first = Box::pin(ask(action));
            tokio::select! {
                _ = &mut first => panic!("no response yet"),
                msg = rx.recv() => assert_eq!(
                    msg.unwrap(),
                    WireMessage::HandOffReceivedFile { transfer_id: "test".into(), action }
                ),
            }
            assert!(ask(action).await.unwrap_err().contains("pending"));
            // A folder reply for the same file must not settle this request.
            state
                .transfers
                .resolve_reveal("viewer", "test".into(), true, None)
                .unwrap();
            assert_eq!(state.transfers.0.lock().unwrap().remote_reveals.len(), 1);
            state
                .transfers
                .resolve_hand_off("viewer", "test", ok, reason)
                .unwrap();
            assert_eq!(first.await, expected);
        }
        assert_eq!(
            ask(action).await.unwrap_err(),
            "Remote file request timed out"
        );
        assert!(state.transfers.0.lock().unwrap().remote_reveals.is_empty());
    }

    #[tokio::test]
    async fn stop_cancels_reveal_waiting_for_control_capacity() {
        let (state, mut rx) = viewer();
        let tx = state
            .lock()
            .unwrap()
            .viewer("viewer")
            .unwrap()
            .sender
            .clone()
            .unwrap();
        while tx.capacity() > 0 {
            tx.try_send(WireMessage::Ping { timestamp_ms: 0 }).unwrap();
        }
        let mut open = Box::pin(request(&state, "main", "viewer".into(), "test".into()));
        tokio::select! {
            biased;
            _ = &mut open => panic!("queue is full"),
            _ = tokio::task::yield_now() => {}
        }
        state.transfers.stop_session("viewer");
        rx.recv().await.unwrap();
        assert!(open.await.is_err());
        assert_eq!(tx.capacity(), 1);
    }

    #[test]
    fn peer_tag_policy_reveal_and_handoff_recheck_current_host_access() {
        use tailnet_desk_protocol::{AuthMode, PeerInboundPolicy};
        let home = disk::tests::Profile::new();
        let store = HostStore::for_dir(home.0.clone(), false);
        let (state, gate, _rx) = receiving();
        let peer = tagged_file_peer();
        let ip = peer.tailscale_ip.to_string();
        let rule = |policy| {
            store
                .set_peer_inbound_policy(
                    &peer.tailnet_name,
                    &peer.peer_id,
                    &peer.host_name,
                    &ip,
                    policy,
                )
                .unwrap();
        };
        let mut tags = PeerTagPolicy {
            network: peer.tailnet_name.clone(),
            dns_suffix: peer.tag_dns_suffix().into(),
            blocked_tags: peer.tags.clone(),
            inactive_tags: peer.tags.clone(),
            ..Default::default()
        };
        store.change_peer_tag_policy(&tags).unwrap();
        let entry = {
            let mut inner = state.lock().unwrap();
            inner.session(&gate.session_id).unwrap().peer = Some(peer.clone());
            let mut registry = state.transfers.0.lock().unwrap();
            let mut dto = registry.active.remove("test").unwrap().dto;
            dto.state = "done";
            dto.saved_name = Some("test.txt".into());
            let root = Downloads::open_configured(Some(&home.0)).unwrap().root;
            let path = root.path.join("test.txt");
            std::fs::write(&path, b"received").unwrap();
            registry.history.push(dto, Some(path), Some(root), None);
            registry
                .admit_reveal(&gate.session_id, "test", Instant::now())
                .unwrap()
        };
        let guard = || host_guard(&state, &store, &entry, &gate.tx, true);
        rule(PeerInboundPolicy::Blocked);
        assert_eq!(guard().err().unwrap(), DESKTOP);
        rule(PeerInboundPolicy::AlwaysApprove);
        assert_eq!(guard().err().unwrap(), DESKTOP);
        state
            .lock()
            .unwrap()
            .session(&gate.session_id)
            .unwrap()
            .host_auth_mode = Some(AuthMode::HostApprovalPopup);
        drop(guard().unwrap());
        rule(PeerInboundPolicy::Trusted);
        let mut written = false;
        let result = copy_guarded_path(
            "test.txt",
            || guard().ok(),
            |_, allow| {
                store
                    .set_peer_view_only(
                        &peer.tailnet_name,
                        &peer.peer_id,
                        &peer.host_name,
                        &ip,
                        true,
                    )
                    .unwrap();
                written = allow();
                Ok(Some(u32::MAX))
            },
        );
        assert!(result.is_err());
        assert!(!written);
        assert_eq!(guard().err().unwrap(), DESKTOP);
        store
            .set_peer_view_only(
                &peer.tailnet_name,
                &peer.peer_id,
                &peer.host_name,
                &ip,
                false,
            )
            .unwrap();
        drop(guard().unwrap());
        tags.inactive_tags.clear();
        store.change_peer_tag_policy(&tags).unwrap();
        assert_eq!(guard().err().unwrap(), DESKTOP);
    }

    #[test]
    fn evicted_host_receipt_cannot_copy_or_reopen_after_transfer_id_reuse() {
        let (state, gate, _rx) = receiving();
        let home = disk::tests::Profile::new();
        let store = HostStore::for_dir(home.0.clone(), false);
        state
            .lock()
            .unwrap()
            .session(&gate.session_id)
            .unwrap()
            .peer = Some(tagged_file_peer());
        let root = Downloads::open_configured(Some(&home.0)).unwrap().root;
        let old_path = root.path.join("test.txt");
        let new_path = root.path.join("test (1).txt");
        std::fs::write(&old_path, b"old").unwrap();
        std::fs::write(&new_path, b"new").unwrap();
        let (old, mut saved) = {
            let mut registry = state.transfers.0.lock().unwrap();
            let mut saved = registry.active.remove("test").unwrap().dto;
            saved.state = "done";
            saved.saved_name = Some("test.txt".into());
            saved.total_bytes = 3;
            registry.history.push(
                saved.clone(),
                Some(old_path.clone()),
                Some(root.clone()),
                None,
            );
            let entry = registry
                .admit_reveal(&gate.session_id, "test", Instant::now())
                .unwrap();
            (entry, saved)
        };
        let guard = || host_guard(&state, &store, &old, &gate.tx, true);
        drop(guard().unwrap());
        let target = old.target().unwrap();
        let mut written = false;
        let result = copy_guarded_path(
            target.path.to_str().unwrap(),
            || guard().ok(),
            |_, allow| {
                // Another app held the clipboard until the ID was free and reused.
                {
                    let mut registry = state.transfers.0.lock().unwrap();
                    for i in 0..64 {
                        let mut other = saved.clone();
                        other.transfer_id = i.to_string();
                        registry.history.push(other, None, None, None);
                    }
                    saved.saved_name = Some("test (1).txt".into());
                    registry
                        .history
                        .push(saved, Some(new_path.clone()), Some(root), None);
                }
                written = allow();
                Ok(Some(u32::MAX))
            },
        );
        assert!(result.is_err());
        assert!(!written);
        assert_eq!(guard().err().unwrap(), UNKNOWN);
        assert_eq!(std::fs::read(&old_path).unwrap(), b"old");

        let current = state
            .transfers
            .0
            .lock()
            .unwrap()
            .admit_reveal(&gate.session_id, "test", Instant::now())
            .unwrap();
        drop(host_guard(&state, &store, &current, &gate.tx, true).unwrap());
        assert_eq!(current.target().unwrap().path, new_path);
        state
            .lock()
            .unwrap()
            .incoming
            .as_mut()
            .unwrap()
            .info
            .session_id = "other".into();
        assert_eq!(
            host_guard(&state, &store, &current, &gate.tx, true)
                .err()
                .unwrap(),
            DESKTOP
        );
    }

    #[test]
    fn desktop_rate_limit_is_per_session_and_survives_control_toggles() {
        let transfers = Transfers::default();
        let now = Instant::now();
        let admit = |id, time| {
            transfers
                .0
                .lock()
                .unwrap()
                .admit_reveal(id, "missing", time)
                .err()
                .unwrap()
        };
        for _ in 0..4 {
            assert_eq!(admit("a", now), UNKNOWN);
        }
        assert_eq!(admit("a", now), RATE_LIMITED);
        assert_eq!(admit("b", now), UNKNOWN);
        transfers.stop_session("a");
        assert_eq!(admit("a", now), RATE_LIMITED);
        assert_eq!(admit("a", now + Duration::from_secs(5)), UNKNOWN);
        assert!(!transfers.0.lock().unwrap().reveal_times.contains_key("b"));
    }
}

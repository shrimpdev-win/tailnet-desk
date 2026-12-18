//! Session-bound viewer requests and desktop host reveal handling.
use super::*;
use tailnet_desk_protocol::{
    transfer_reason::{DESKTOP, DESTINATION, RATE_LIMITED, UNKNOWN},
    EXT_REMOTE_FILE_REVEAL,
};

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
        let mut registry = self.0.lock().map_err(|_| "Transfers unavailable")?;
        if let Some(reply) = registry.remote_reveals.remove(&(session.into(), id)) {
            let _ = reply.send(if ok {
                Ok(())
            } else {
                Err(transfer_reason::reveal_from_wire(reason))
            });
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
    let (tx, mut pending) = {
        let inner = state.lock()?;
        if label != "main" {
            inner.check_viewer(label, &session_id)?;
        }
        let session = inner.viewer(&session_id)?;
        if !session
            .info
            .capabilities
            .iter()
            .any(|c| c == EXT_REMOTE_FILE_REVEAL)
        {
            return Err("Remote folder reveal requires host update".into());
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
        registry
            .history
            .reveal_entry(&session_id, &transfer_id, false)
            .ok_or(UNKNOWN)?;
        let key = (session_id, transfer_id.clone());
        let std::collections::hash_map::Entry::Vacant(slot) =
            registry.remote_reveals.entry(key.clone())
        else {
            return Err("Remote folder open already pending".into());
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
    tokio::select! {
        biased;
        _ = &mut pending.rx => return Err("Session unavailable".into()),
        sent = send_control(&tx, WireMessage::RevealReceivedFile { transfer_id }) => sent?,
    }
    timeout(Duration::from_secs(5), &mut pending.rx)
        .await
        .map_err(|_| "Remote folder open timed out")?
        .map_err(|_| "Session unavailable")??;
    Ok(true)
}

impl Registry {
    fn admit_reveal(&mut self, session: &str, id: &str, now: Instant) -> R<history::Entry> {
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
            .ok_or_else(|| UNKNOWN.into())
    }
}

pub(crate) fn handle_remote_reveal(
    app: &AppHandle,
    session: &str,
    transfer_id: String,
    responses: mpsc::Sender<WireMessage>,
) {
    let state = app.state::<AppState>().inner().clone();
    let session = session.to_owned();
    // Admit before dispatch so a flood cannot fill the blocking pool.
    let entry = state
        .transfers
        .0
        .lock()
        .map_err(|_| transfer_reason::BUSY.to_owned())
        .and_then(|mut registry| registry.admit_reveal(&session, &transfer_id, Instant::now()));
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
    tauri::async_runtime::spawn(async move {
        let tx = responses.clone();
        let result = blocking(move || {
            let check = || -> R<()> {
                if !interactive() || tx.is_closed() {
                    return Err(DESKTOP.into());
                }
                let inner = state.lock()?;
                let host = inner
                    .incoming
                    .as_ref()
                    .filter(|s| s.info.session_id == session)
                    .ok_or(DESKTOP)?;
                if !permitted(host)
                    || host.info.uipi_blocked
                    || host
                        .sender
                        .as_ref()
                        .is_none_or(|sender| !sender.same_channel(&tx))
                {
                    return Err(DESKTOP.into());
                }
                Ok(())
            };
            check()?;
            let target = entry.target().map_err(|_| DESTINATION)?;
            check()?;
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
    use super::super::tests::{pending, sender};
    use super::*;

    fn viewer() -> (AppState, mpsc::Receiver<WireMessage>) {
        let (state, rx) = sender();
        let mut dto = pending().dto;
        dto.direction = "send";
        dto.session_id = "viewer".into();
        dto.state = "done";
        dto.is_host = false;
        state
            .transfers
            .0
            .lock()
            .unwrap()
            .history
            .push(dto, None, None);
        state
            .lock()
            .unwrap()
            .session("viewer")
            .unwrap()
            .info
            .capabilities
            .push(EXT_REMOTE_FILE_REVEAL.into());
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

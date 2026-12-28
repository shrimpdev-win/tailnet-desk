//! Explicit local Explorer selection. Only metadata and a one-use ticket leave native code.
use super::*;
use tailnet_desk_input::{clipboard_sequence, FileDropRead, StrictFileDropError};

const EMPTY: &str = "[td:clipboardFiles.empty] Copy local files in Explorer first.";
const BLOCKED: &str = "[td:clipboardFiles.blocked] Choose files allowed for sharing.";
const LIMIT: &str = "[td:clipboardFiles.limit] Copy up to eight files at once.";
const UNSUPPORTED: &str =
    "[td:clipboardFiles.unsupported] Choose readable local files up to 10 GiB.";
const CHANGED: &str = "[td:clipboardFiles.changed] Focus the viewer and preview the files again.";
const BUSY: &str = "[td:clipboardFiles.busy] Try again when the clipboard is available.";

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CopiedFile {
    pub(crate) name: String,
    pub(crate) size_bytes: u64,
}

#[derive(Serialize)]
pub(crate) struct CopiedFilesPreview {
    pub(crate) ticket: String,
    pub(crate) files: Vec<CopiedFile>,
}

struct Grant {
    permit: SendPermit,
    sequence: u32,
    expires: Instant,
    sources: Vec<Source>,
}

// An empty slot reserves this viewer during native preparation or dispatch.
// Removing it on stop prevents an in-flight operation from republishing a grant.
pub(super) struct Slot {
    pub(super) session: String,
    ticket: String,
    grant: Option<Grant>,
    _cancel_expiry: oneshot::Sender<()>,
}

impl Slot {
    fn matches(&self, session: &str, ticket: &str) -> bool {
        self.session == session && token_matches(self.ticket.as_bytes(), ticket.as_bytes())
    }
}

struct Lease {
    registry: Weak<Mutex<Registry>>,
    label: String,
    ticket: String,
}

impl Lease {
    fn reserve(
        transfers: &Transfers,
        label: &str,
        session: &str,
    ) -> R<(Self, oneshot::Receiver<()>)> {
        let ticket = random_hex();
        let (cancel, cancelled) = oneshot::channel();
        let mut registry = transfers.0.lock().map_err(|_| CHANGED)?;
        if registry
            .copied
            .get(label)
            .is_some_and(|slot| slot.session != session || slot.grant.is_none())
        {
            return Err(BUSY.into());
        }
        registry.copied.insert(
            label.into(),
            Slot {
                session: session.into(),
                ticket: ticket.clone(),
                grant: None,
                _cancel_expiry: cancel,
            },
        );
        Ok((
            Self {
                registry: Arc::downgrade(&transfers.0),
                label: label.into(),
                ticket,
            },
            cancelled,
        ))
    }

    fn publish(&self, grant: Grant) -> R<CopiedFilesPreview> {
        let files = grant
            .sources
            .iter()
            .map(|source| CopiedFile {
                name: source.name.clone(),
                size_bytes: source.size,
            })
            .collect();
        let registry = self.registry.upgrade().ok_or(CHANGED)?;
        let mut registry = registry.lock().map_err(|_| CHANGED)?;
        let slot = registry
            .copied
            .get_mut(&self.label)
            .filter(|slot| slot.ticket == self.ticket)
            .ok_or(CHANGED)?;
        slot.grant = Some(grant);
        Ok(CopiedFilesPreview {
            ticket: self.ticket.clone(),
            files,
        })
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(registry) = self.registry.upgrade() {
            let mut registry = registry.lock().unwrap_or_else(|e| e.into_inner());
            if registry
                .copied
                .get(&self.label)
                .is_some_and(|slot| slot.ticket == self.ticket)
            {
                registry.copied.remove(&self.label);
            }
        }
    }
}

fn claim(transfers: &Transfers, label: &str, id: &str, ticket: &str) -> R<Grant> {
    let mut registry = transfers.0.lock().map_err(|_| CHANGED)?;
    registry
        .copied
        .get_mut(label)
        .filter(|slot| slot.matches(id, ticket))
        .and_then(|slot| slot.grant.take())
        .ok_or_else(|| CHANGED.into())
}

fn retire(transfers: &Transfers, label: &str, id: &str, ticket: &str) -> bool {
    let mut registry = transfers.0.lock().unwrap_or_else(|e| e.into_inner());
    if registry
        .copied
        .get(label)
        .is_some_and(|s| s.matches(id, ticket))
    {
        registry.copied.remove(label);
        return true;
    }
    false
}

fn authorize(state: &AppState, window: &WebviewWindow, id: &str) -> R<SendPermit> {
    let label = window.label();
    if label == "main" {
        return Err(CHANGED.into());
    }
    let hwnd = crate::focus::window_hwnd_if_focused(window).ok_or(CHANGED)?;
    let permit = SendPermit::capture(state, label, id, false).map_err(|_| CHANGED)?;
    let inner = state.lock().map_err(|_| CHANGED)?;
    let session = inner.viewer(id).map_err(|_| CHANGED)?;
    if !session.window_monitors.contains_key(label)
        || !supports_transfer(session)
        || session.desktop_held.get()
        || session.info.uipi_blocked
        || permit.tx.is_closed()
        || session
            .sender
            .as_ref()
            .is_none_or(|tx| !permit.matches(tx, session.desktop_generation))
        || !crate::focus::hwnd_is_foreground(hwnd)
    {
        return Err(CHANGED.into());
    }
    Ok(permit)
}

fn recheck(
    original: &SendPermit,
    current: &SendPermit,
    sequence: u32,
    observed: u32,
    expires: Instant,
    now: Instant,
) -> R<()> {
    if sequence == 0
        || sequence != observed
        || now >= expires
        || original.label != current.label
        || !original.matches(&current.tx, current.epoch)
        || current.tx.is_closed()
    {
        return Err(CHANGED.into());
    }
    Ok(())
}

fn selection(read: Result<FileDropRead, StrictFileDropError>) -> R<Vec<PathBuf>> {
    match read {
        Ok(FileDropRead::Excluded) => Err(BLOCKED.into()),
        Ok(FileDropRead::Unavailable) => Err(EMPTY.into()),
        Ok(FileDropRead::Files(paths)) => Ok(paths),
        Err(StrictFileDropError::Limit) => Err(LIMIT.into()),
        Err(StrictFileDropError::Input(e)) if e.is_busy_error() => Err(BUSY.into()),
        Err(_) => Err(UNSUPPORTED.into()),
    }
}

fn open_batch(paths: Vec<PathBuf>) -> R<Vec<Source>> {
    if paths.len() > MAX_DROP_FILES {
        return Err(LIMIT.into());
    }
    if paths.is_empty() {
        return Err(EMPTY.into());
    }
    paths
        .into_iter()
        .map(|path| Source::open(path, false).map_err(|_| UNSUPPORTED.to_string()))
        .collect()
}

#[tauri::command]
pub(crate) async fn prepare_copied_files(
    app: AppHandle,
    window: WebviewWindow,
    session_id: String,
) -> R<CopiedFilesPreview> {
    let (preview, lease, cancelled, expires) = tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let permit = authorize(&state, &window, &session_id)?;
        let (lease, cancelled) = Lease::reserve(&state.transfers, window.label(), &session_id)?;
        let sequence = clipboard_sequence();
        if sequence == 0 {
            return Err(CHANGED.to_string());
        }
        let read = Win32ClipboardBridge.read_file_drop_strict(MAX_DROP_FILES);
        if clipboard_sequence() != sequence {
            return Err(CHANGED.into());
        }
        let sources = open_batch(selection(read)?)?;
        let current = authorize(&state, &window, &session_id)?;
        let expires = Instant::now() + DROP_TTL;
        recheck(
            &permit,
            &current,
            sequence,
            clipboard_sequence(),
            expires,
            Instant::now(),
        )?;
        let preview = lease.publish(Grant {
            permit,
            sequence,
            expires,
            sources,
        })?;
        Ok((preview, lease, cancelled, expires))
    })
    .await
    .map_err(|_| CHANGED)??;
    tokio::spawn(async move {
        tokio::select! {
            _ = tokio::time::sleep_until(expires.into()) => {},
            _ = cancelled => {},
        }
        drop(lease);
    });
    Ok(preview)
}

#[tauri::command]
pub(crate) async fn send_copied_files(
    app: AppHandle,
    window: WebviewWindow,
    session_id: String,
    ticket: String,
) -> R<Vec<FileTransferDto>> {
    let state = app.state::<AppState>();
    let label = window.label();
    let Grant {
        permit,
        sequence,
        expires,
        sources,
    } = claim(&state.transfers, label, &session_id, &ticket)?;
    let validate = || {
        let current = authorize(&state, &window, &session_id)?;
        recheck(
            &permit,
            &current,
            sequence,
            clipboard_sequence(),
            expires,
            Instant::now(),
        )
    };
    let result = validate().and_then(|()| {
        start_sources(&app, &session_id, permit.clone(), sources, || {
            validate()?;
            retire(&state.transfers, label, &session_id, &ticket)
                .then_some(())
                .ok_or_else(|| CHANGED.into())
        })
    });
    if result.is_err() {
        retire(&state.transfers, label, &session_id, &ticket);
    }
    result.map_err(|error| match error.as_str() {
        TRANSFER_BUSY => error,
        _ => CHANGED.into(),
    })
}

#[tauri::command]
pub(crate) async fn discard_copied_files(
    window: WebviewWindow,
    state: State<'_, AppState>,
    session_id: String,
    ticket: String,
) -> R<()> {
    retire(&state.transfers, window.label(), &session_id, &ticket);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use disk::tests::Profile;
    use std::fs;
    use tailnet_desk_input::InputError;

    fn permit() -> (SendPermit, mpsc::Receiver<WireMessage>) {
        let (tx, rx) = mpsc::channel(1);
        (
            SendPermit {
                label: "viewer-s-w0".into(),
                slots: Registry::default().send_slots("peer"),
                epoch: 3,
                tx,
                endpoint: ("127.0.0.1:1".parse().unwrap(), "peer".into()),
                remote_id: "host".into(),
            },
            rx,
        )
    }

    #[test]
    fn copied_files_require_same_live_connection_sequence_and_unexpired_ticket() {
        let (first, rx) = permit();
        let now = Instant::now();
        let deadline = now + Duration::from_secs(10);
        let allowed =
            |current: &SendPermit, seq, at| recheck(&first, current, 7, seq, deadline, at).is_ok();
        assert!(allowed(&first, 7, deadline - Duration::from_millis(1)));
        assert!(!allowed(&first, 7, deadline));
        assert!(!allowed(&first, 8, now));
        assert!(recheck(&first, &first, 0, 0, deadline, now).is_err());
        let mut changed = first.clone();
        changed.epoch += 1;
        assert!(!allowed(&changed, 7, now));
        let (resumed, _live) = permit();
        assert!(!allowed(&resumed, 7, now));
        drop(rx);
        assert!(!allowed(&first, 7, now));
    }

    #[test]
    fn copied_files_classify_without_exposing_input_errors() {
        let private = InputError::Clipboard("private".into());
        for (read, expected) in [
            (Ok(FileDropRead::Excluded), BLOCKED),
            (Ok(FileDropRead::Unavailable), EMPTY),
            (Err(InputError::ClipboardBusy.into()), BUSY),
            (Err(private.into()), UNSUPPORTED),
            (Err(StrictFileDropError::Limit), LIMIT),
        ] {
            assert_eq!(selection(read).unwrap_err(), expected);
        }
        assert_eq!(open_batch(vec![]).err().unwrap(), EMPTY);
        assert_eq!(open_batch(vec![PathBuf::new(); 9]).err().unwrap(), LIMIT);
        let share = PathBuf::from(r"\\localhost\share\private.txt");
        assert_eq!(open_batch(vec![share]).err().unwrap(), UNSUPPORTED);
    }

    #[test]
    fn copied_files_hold_only_complete_batches_and_never_remember_paths() {
        let dir = Profile::new();
        let file = dir.0.join("sample.txt");
        fs::write(&file, b"abc").unwrap();
        let mixed = vec![file.clone(), dir.0.clone()];
        assert_eq!(open_batch(mixed).err().unwrap(), UNSUPPORTED);
        fs::write(&file, b"abc").unwrap();
        let transfers = Transfers::default();
        let (permit, _rx) = permit();
        let label = permit.label.clone();
        let (lease, _cancel) = Lease::reserve(&transfers, &label, "s").unwrap();
        let sources = open_batch(vec![file.clone(); 8]).unwrap();
        let preview = lease
            .publish(Grant {
                permit,
                sequence: 7,
                expires: Instant::now() + DROP_TTL,
                sources,
            })
            .unwrap();
        let ticket = &preview.ticket;
        assert_eq!(
            serde_json::to_value(&preview).unwrap(),
            serde_json::json!({
                "ticket": ticket,
                "files": vec![serde_json::json!({"name": "sample.txt", "sizeBytes": 3}); 8],
            })
        );
        assert!(fs::write(&file, b"changed").is_err());
        for (window, session, key) in [
            ("viewer-s-w1", "s", ticket.as_str()),
            (&label, "other", ticket.as_str()),
            (&label, "s", "wrong"),
        ] {
            assert!(!retire(&transfers, window, session, key));
            assert!(claim(&transfers, window, session, key).is_err());
        }
        let grant = claim(&transfers, &label, "s", ticket).unwrap();
        assert!(claim(&transfers, &label, "s", ticket).is_err());
        assert!(grant.sources.iter().all(|s| s.original.is_none()));
        assert!(fs::write(&file, b"changed").is_err());
        drop(grant);
        fs::write(&file, b"changed").unwrap();
    }

    #[test]
    fn copied_files_release_on_cancel_stop_and_expiry_without_reviving_stale_reads() {
        let dir = Profile::new();
        let path = dir.0.join("pending.txt");
        fs::write(&path, b"x").unwrap();
        let transfers = Transfers::default();
        let (permit, _rx) = permit();
        let label = &permit.label;
        let reserve = || Lease::reserve(&transfers, label, "s").unwrap().0;
        let grant = || Grant {
            permit: permit.clone(),
            sequence: 1,
            expires: Instant::now() + DROP_TTL,
            sources: open_batch(vec![path.clone()]).unwrap(),
        };
        let stale = reserve();
        assert!(Lease::reserve(&transfers, label, "s").is_err());
        transfers.stop_session("s");
        assert!(stale.publish(grant()).is_err());
        let first = reserve();
        first.publish(grant()).unwrap();
        let second = reserve();
        second.publish(grant()).unwrap();
        drop(first);
        transfers.stop_session("other");
        assert!(fs::write(&path, b"x").is_err());
        assert!(retire(&transfers, label, "s", &second.ticket));
        fs::write(&path, b"x").unwrap();
        let stopped = reserve();
        stopped.publish(grant()).unwrap();
        transfers.stop_session("s");
        fs::write(&path, b"x").unwrap();
        let expired = reserve();
        expired.publish(grant()).unwrap();
        drop(expired);
        fs::write(&path, b"x").unwrap();
    }
}

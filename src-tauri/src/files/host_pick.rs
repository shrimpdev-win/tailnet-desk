//! A return transfer starts with a user gesture in a connected viewer. The
//! host selects a single file in its own desktop. The viewer always initiates
//! the pinned auxiliary connection, even when the bytes travel back to it.
use super::*;
use tailnet_desk_protocol::decode_wire_message;

const PICK_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_OFFER: usize = 4096;
// Rejected requests do not occupy an active transfer slot.
static WAITING_REFUSALS: Semaphore = Semaphore::const_new(MAX_ACTIVE);

#[tauri::command]
pub(crate) async fn request_host_file(
    app: AppHandle,
    window: WebviewWindow,
    session_id: String,
) -> R<FileTransferDto> {
    if !crate::focus::window_is_focused(&window) {
        return Err("Focused viewer required".into());
    }
    let target = SendPermit::capture(&app.state::<AppState>(), window.label(), &session_id, false)?;
    let offer = Offer {
        id: random_hex(),
        name: String::new(),
        size: 0,
        token: Zeroizing::default(),
        copy_path_to_clipboard: false,
    };
    let mut job = Job::register(&app, &session_id, offer, Route::Request(&target))?;
    let token = Zeroizing::new(format!("{}{}", random_hex(), random_hex()));
    let dto = job.dto.clone();
    job.emit();
    spawn_receive(job, Incoming::Requested(target, token));
    Ok(dto)
}

fn selection(message: WireMessage, expected: &str) -> R<(Offer, String)> {
    match message {
        WireMessage::FileOffer {
            transfer_id,
            file_name,
            size_bytes,
            sha256_hex,
            token,
            ..
        } => {
            let offer = Offer {
                id: transfer_id,
                name: file_name,
                size: size_bytes,
                token: Zeroizing::new(token),
                copy_path_to_clipboard: false,
            };
            if offer.id != expected {
                return Err("Invalid file offer metadata".into());
            }
            validate_offer(&offer, &sha256_hex)?;
            Ok((offer, sha256_hex))
        }
        WireMessage::FileCancel {
            transfer_id,
            reason,
        } if transfer_id == expected => Err(safe_reason(&reason).into()),
        _ => Err("Invalid file offer metadata".into()),
    }
}

// Do not surface arbitrary peer strings or paths, including mid-stream errors. A host may
// say more closely why it cannot read the chosen file; only these fixed reasons count.
fn safe_reason(reason: &str) -> &'static str {
    match reason {
        "Cancelled" => "Cancelled",
        "Host file unavailable" => "Host file unavailable",
        "Host file too large" => "[td:file.hostTooLarge] File too large",
        "Host file in use" => "[td:file.hostInUse] Host file unavailable",
        "Host file not local" => "[td:file.hostNotLocal] Host file unavailable",
        "Host file online only" => "[td:file.hostOnlineOnly] Host file unavailable",
        transfer_reason::BUSY => transfer_reason::BUSY,
        transfer_reason::USER => transfer_reason::USER,
        _ => "Host file picker unavailable",
    }
}

pub(super) fn cancel_reason(wire: &[u8], expected: &str) -> Option<&'static str> {
    if wire.len() > MAX_OFFER {
        return None;
    }
    match decode_wire_message(wire).ok()? {
        (
            WireMessage::FileCancel {
                transfer_id,
                reason,
            },
            used,
        ) if used == wire.len() && transfer_id == expected => Some(safe_reason(&reason)),
        _ => None,
    }
}

async fn read_selection(
    stream: &mut (impl tokio::io::AsyncRead + Unpin),
    id: &str,
) -> R<(Offer, String)> {
    let bytes = timeout(PICK_TIMEOUT, packet(stream, MAX_OFFER))
        .await
        .map_err(|_| "File transfer timed out")??;
    let (message, _) = decode_wire_message(&bytes).map_err(|_| "Invalid file offer metadata")?;
    selection(message, id)
}

pub(super) async fn request(
    job: &mut Job,
    target: SendPermit,
    token: Zeroizing<String>,
) -> R<(String, TailnetTlsStream)> {
    let gate = job.gate();
    gate.validate(interactive(), Some(&target))?;
    gate.publish_file_request(
        target.endpoint.0,
        || file_tag_policy(job.app.clone()),
        refresh_file_peer,
        interactive,
        || WireMessage::HostFilePick {
            transfer_id: job.dto.transfer_id.clone(),
            token: token.to_string(),
        },
    )
    .await?;
    job.offer_sent = true;
    match job.reply().await? {
        Reply::Accepted => {}
        Reply::Failed(reason, diag) => {
            job.dto.diag = diag;
            return Err(reason.into());
        }
        _ => return Err("Invalid file transfer response".into()),
    }
    gate.validate(interactive(), Some(&target))?;
    let mut stream = attach_stream(job, target.clone(), token).await?;
    let (offer, hash) = tokio::select! {
        biased;
        error = revoked(&gate, interactive) => return Err(error),
        result = read_selection(&mut stream, &job.dto.transfer_id) => result?,
    };
    gate.validate(interactive(), Some(&target))?;
    job.dto.file_name = offer.name;
    job.dto.total_bytes = offer.size;
    job.dto.state = "transferring";
    job.emit();
    Ok((hash, stream))
}

// The GUI host has no service supervisor. Check that this is still the
// authorized desktop, connection and display epoch during a long user choice.
async fn revoked(gate: &TransferGate, desktop: impl Fn() -> bool) -> String {
    loop {
        if let Err(error) = gate.check_on(desktop()) {
            return error;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn host_desktop() -> bool {
    tailnet_desk_service::console_desktop() == DesktopKind::Default
}

fn refusal(transfer_id: String, error: &str) -> WireMessage {
    let reason = match error {
        // The desktop or the permission changed since the request was admitted.
        "Transfer stopped" => transfer_reason::DESKTOP,
        error => transfer_reason::from_local(error, false),
    };
    WireMessage::FileAccept {
        transfer_id,
        accepted: false,
        reason: Some(reason.into()),
        saved_name: None,
        diag: None,
    }
}

/// Accepts the request and serves it until `stopped`. The viewer waits for an answer,
/// so a request that ends before it was accepted is refused.
async fn run(
    tx: &mpsc::Sender<WireMessage>,
    transfer_id: String,
    stopped: impl Future<Output = String>,
    check: impl Future<Output = R<()>>,
    serve: impl Future<Output = R<()>>,
) {
    // Approval and refusal own the same queue position and the same deadline.
    let reserve = reserve_control(tx);
    tokio::pin!(reserve, stopped);
    let (slot, denied) = tokio::select! {
        biased;
        error = &mut stopped => (reserve.await, Some(error)),
        result = &mut reserve => (result, None),
    };
    let Ok(permit) = slot else {
        tracing::warn!("File selection response could not be delivered");
        return;
    };
    let decision = match denied {
        Some(error) => Err(error),
        None => tokio::select! {
            biased;
            error = &mut stopped => Err(error),
            result = check => result,
        },
    };
    if let Err(error) = decision {
        permit.send(refusal(transfer_id, &error));
        return;
    }
    permit.send(WireMessage::FileAccept {
        transfer_id,
        accepted: true,
        reason: None,
        saved_name: None,
        diag: None,
    });
    tokio::select! {
        biased;
        _ = stopped => {}
        _ = serve => {}
    }
}

fn check_picker(
    gate: &TransferGate,
    store: &HostStore,
    verify: impl FnOnce(Ipv4Addr) -> Option<VerifiedPeer>,
    desktop: impl Fn() -> bool,
) -> R<()> {
    gate.check_file_offer(|| gate.host_file_policy(store), verify, desktop)
        .map(drop)
}

async fn picker_permitted(app: AppHandle, gate: Arc<TransferGate>) -> bool {
    blocking(move || {
        check_picker(
            &gate,
            &crate::device_access::local_store(&app)?,
            |ip| CliTailscaleClient::new().verify_peer(ip).ok(),
            host_desktop,
        )
    })
    .await
    .is_ok()
}

/// Serves an admitted request until it is cancelled or its permission ends.
async fn serve_admitted(
    gate: &TransferGate,
    desktop: impl Fn() -> bool + Copy,
    check_tags: impl Future<Output = bool>,
    serve: impl Future<Output = R<()>>,
) {
    let mut cancel = gate.cancel.clone();
    let stopped = async {
        tokio::select! {
            biased;
            _ = cancel.wait_for(|v| *v) => "Cancelled".to_owned(),
            error = revoked(gate, desktop) => error,
        }
    };
    let check = async {
        if !check_tags.await {
            return Err("Transfer permission revoked".into());
        }
        gate.check_on(desktop())
    };
    run(&gate.tx, gate.transfer_id.clone(), stopped, check, serve).await;
}

/// The session reader must never wait for capacity. Only a temporarily full
/// queue needs a worker, and it can only answer on this exact connection.
fn turn_down(state: &AppState, id: &str, transfer_id: String, error: &str) -> R<()> {
    let (tx, message) = {
        let mut inner = state.lock()?;
        let Some(tx) = &inner.session(id)?.sender else {
            return Ok(());
        };
        let Err(mpsc::error::TrySendError::Full(message)) =
            tx.try_send(refusal(transfer_id, error))
        else {
            return Ok(());
        };
        (tx.clone(), message)
    };
    let Ok(slot) = WAITING_REFUSALS.try_acquire() else {
        tracing::warn!("Too many pending file selection refusals");
        return Ok(());
    };
    tokio::spawn(async move {
        let _slot = slot;
        if send_control(&tx, message).await.is_err() {
            tracing::warn!("File selection refusal could not be delivered");
        }
    });
    Ok(())
}

pub(super) fn admit(
    app: &AppHandle,
    id: &str,
    transfer_id: String,
    token: Zeroizing<String>,
) -> R<()> {
    let offer = Offer {
        id: transfer_id.clone(),
        name: String::new(),
        size: 0,
        token,
        copy_path_to_clipboard: false,
    };
    let admission = validate_ids(&offer).and_then(|()| {
        if host_desktop() {
            Job::register(app, id, offer, Route::Serve)
        } else {
            Err("Transfer permission revoked".into())
        }
    });
    let mut job = match admission {
        Ok(job) => job,
        Err(error) => return turn_down(&app.state::<AppState>(), id, transfer_id, &error),
    };
    tokio::spawn(async move {
        let gate = Arc::new(job.gate());
        let app = job.app.clone();
        let permitted = || picker_permitted(app.clone(), gate.clone());
        let serve = async {
            let Reply::Attached(stream) = job.reply().await? else {
                return Err("Missing file stream".into());
            };
            gate.check_on(host_desktop())?;
            tailnet_desk_service::serve_local_selection(*stream, transfer_id, permitted).await
        };
        serve_admitted(&gate, host_desktop, permitted(), serve).await;
        // This side never owns a received file or a remote filesystem path.
        // Drop removes the short-lived stream reservation without persisting it.
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer(id: &str, name: &str) -> WireMessage {
        WireMessage::FileOffer {
            transfer_id: id.into(),
            file_name: name.into(),
            size_bytes: 7,
            sha256_hex: "12".repeat(32),
            token: "34".repeat(32),
            copy_path_to_clipboard: false,
        }
    }

    fn answers(rx: &mut mpsc::Receiver<WireMessage>) -> Vec<(bool, Option<String>)> {
        let mut answers = Vec::new();
        while let Ok(message) = rx.try_recv() {
            let WireMessage::FileAccept {
                accepted, reason, ..
            } = message
            else {
                panic!("unexpected answer");
            };
            answers.push((accepted, reason));
        }
        answers
    }

    #[tokio::test]
    async fn peer_tag_policy_inactive_picker_still_checks_device_rule_approval_and_control() {
        use tailnet_desk_protocol::PeerInboundPolicy;
        let home = disk::tests::Profile::new();
        let store = HostStore::for_dir(home.0.clone(), false);
        let (state, gate, mut rx) = super::super::tests::waiting_host_picker();
        let peer = state
            .lock()
            .unwrap()
            .session(&gate.session_id)
            .unwrap()
            .peer
            .clone()
            .unwrap();
        let mut policy = PeerTagPolicy {
            network: peer.tailnet_name.clone(),
            dns_suffix: peer.tag_dns_suffix().into(),
            blocked_tags: peer.tags.clone(),
            inactive_tags: peer.tags.clone(),
            ..Default::default()
        };
        store.change_peer_tag_policy(&policy).unwrap();
        use tailnet_desk_protocol::AuthMode::{HostApprovalPopup, RememberedDevice, UnattendedPin};
        use PeerInboundPolicy::{AlwaysApprove, Blocked, Trusted};
        let ip = peer.tailscale_ip.to_string();
        for (rule, mode, capped, allowed) in [
            (Blocked, HostApprovalPopup, false, false),
            (AlwaysApprove, RememberedDevice, false, false),
            (AlwaysApprove, HostApprovalPopup, false, true),
            (Trusted, UnattendedPin, true, false),
            (Trusted, UnattendedPin, false, true),
        ] {
            store
                .set_peer_inbound_policy(
                    &peer.tailnet_name,
                    &peer.peer_id,
                    &peer.host_name,
                    &ip,
                    rule,
                )
                .unwrap();
            store
                .set_peer_view_only(
                    &peer.tailnet_name,
                    &peer.peer_id,
                    &peer.host_name,
                    &ip,
                    capped,
                )
                .unwrap();
            state
                .lock()
                .unwrap()
                .session(&gate.session_id)
                .unwrap()
                .host_auth_mode = Some(mode);
            let check = async {
                check_picker(&gate, &store, |_| panic!("inactive tag lookup"), || true).is_ok()
            };
            serve_admitted(&gate, || true, check, async {
                assert!(allowed);
                Ok(())
            })
            .await;
            let reply = answers(&mut rx);
            assert_eq!(reply.len(), 1);
            assert_eq!(reply[0].0, allowed, "{rule:?} / {mode:?} / {capped}");
        }

        // Trust cannot override a reactivated block after the dialog opens.
        policy.inactive_tags.clear();
        store.change_peer_tag_policy(&policy).unwrap();
        assert!(check_picker(&gate, &store, |_| Some(peer), || true).is_err());
    }

    /// What `admit` starts for a request, with the permission of a real session.
    #[tokio::test]
    async fn an_admitted_request_that_loses_its_permission_at_once_is_refused() {
        let refused = |why: &str| vec![(false, Some(why.to_owned()))];
        let desktop_lost = refused(transfer_reason::DESKTOP);
        type Change = fn(&AppState);
        let changes: [Change; 4] = [
            |state| {
                let mut inner = state.lock().unwrap();
                inner
                    .session("host-session")
                    .unwrap()
                    .desktop_held
                    .set(true);
            },
            |state| {
                let mut inner = state.lock().unwrap();
                inner.session("host-session").unwrap().info.privacy_paused = true;
            },
            |state| {
                let mut inner = state.lock().unwrap();
                inner.session("host-session").unwrap().info.view_only = true;
            },
            |state| state.transfers.stop_session("host-session"),
        ];
        for (number, change) in changes.into_iter().enumerate() {
            let (state, gate, mut rx) = super::super::tests::receiving();
            change(&state);
            serve_admitted(&gate, || true, async { true }, async { panic!("served") }).await;
            let told = answers(&mut rx);
            assert!(
                matches!(told[..], [(false, Some(_))]),
                "change {number}: {told:?}"
            );
            assert!(number == 3 || told == desktop_lost, "change {number}");
        }
        let (_state, gate, mut rx) = super::super::tests::receiving();
        serve_admitted(&gate, || false, async { true }, async { panic!("served") }).await;
        assert_eq!(answers(&mut rx), desktop_lost);
        // An unavailable or rejected fresh tag proof must not open the picker.
        serve_admitted(&gate, || true, async { false }, async { panic!("served") }).await;
        assert_eq!(answers(&mut rx), desktop_lost);
        // With nothing in the way it is accepted, and that is the only answer.
        serve_admitted(&gate, || true, async { true }, async { Ok(()) }).await;
        assert_eq!(answers(&mut rx), [(true, None)]);
        // One that is not admitted at all is answered as well.
        let (state, _gate, mut rx) = super::super::tests::receiving();
        for (error, why) in [
            ("Transfer permission revoked", transfer_reason::DESKTOP),
            ("Invalid transfer offer", transfer_reason::METADATA),
        ] {
            turn_down(&state, "host-session", "test".into(), error).unwrap();
            assert_eq!(answers(&mut rx), refused(why));
        }
    }

    #[tokio::test]
    async fn a_request_that_ends_before_it_is_accepted_is_refused() {
        let revoked = "Transfer permission revoked".to_owned();
        let refused = vec![(false, Some(transfer_reason::DESKTOP.to_owned()))];
        let never = std::future::pending::<String>;
        let (tx, mut rx) = mpsc::channel(4);
        // The desktop changed right after the request was admitted.
        let check = async { Err(revoked.clone()) };
        run(&tx, "a".into(), never(), check, async { Ok(()) }).await;
        assert_eq!(answers(&mut rx), refused);
        for error in [revoked.clone(), "Transfer stopped".into()] {
            let stopped = std::future::ready(error);
            run(&tx, "a".into(), stopped, async { Ok(()) }, async { Ok(()) }).await;
            assert_eq!(answers(&mut rx), refused);
        }
        // An accepted request ends with its stream.
        let serve = async { Err("Missing file stream".into()) };
        run(&tx, "a".into(), never(), async { Ok(()) }, serve).await;
        assert_eq!(answers(&mut rx), [(true, None)]);
    }

    #[tokio::test]
    async fn failed_or_cancelled_picker_check_keeps_its_reserved_response_slot() {
        for cancel in [false, true] {
            let (tx, mut rx) = mpsc::channel(1);
            let (stop, stopped) = oneshot::channel();
            let (verdict, checked) = oneshot::channel();
            let approval = run(
                &tx,
                "picker".into(),
                async { stopped.await.unwrap() },
                async { checked.await.unwrap() },
                async { panic!("refused picker was served") },
            );
            tokio::pin!(approval);
            tokio::select! {
                biased;
                _ = &mut approval => panic!("approval did not wait for verification"),
                _ = std::future::ready(()) => {}
            }
            let later = tx.send(WireMessage::Pong { timestamp_ms: 2 });
            tokio::pin!(later);
            tokio::select! {
                biased;
                _ = &mut later => panic!("the picker did not reserve its slot"),
                _ = std::future::ready(()) => {}
            }
            if cancel {
                stop.send("Transfer stopped".to_owned()).unwrap();
            } else {
                verdict
                    .send(Err("Transfer permission revoked".into()))
                    .unwrap();
            }
            tokio::select! {
                biased;
                _ = &mut approval => {}
                _ = std::future::ready(()) => panic!("refusal lost its queue position"),
            }
            assert_eq!(
                rx.try_recv().unwrap(),
                refusal("picker".into(), "Transfer stopped")
            );
            later.await.unwrap();
            assert_eq!(
                rx.try_recv().unwrap(),
                WireMessage::Pong { timestamp_ms: 2 }
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_picker_queue_never_restarts_the_control_deadline() {
        for cancel in [false, true] {
            let (tx, _rx) = mpsc::channel(1);
            let _occupied = tx.reserve().await.unwrap();
            let stopped = async {
                if cancel {
                    tokio::time::sleep(CONTROL_TIMEOUT / 2).await;
                } else {
                    std::future::pending::<()>().await;
                }
                "Cancelled".to_owned()
            };
            let started = tokio::time::Instant::now();
            run(
                &tx,
                "picker".into(),
                stopped,
                async { panic!("no slot") },
                async { panic!("no approval") },
            )
            .await;
            assert!(started.elapsed() >= CONTROL_TIMEOUT);
            assert!(started.elapsed() < CONTROL_TIMEOUT + Duration::from_secs(1));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn busy_picker_refusals_survive_temporary_backpressure_but_are_bounded() {
        let (state, gate, mut rx) = super::super::tests::receiving();
        let occupied = gate.tx.reserve().await.unwrap();
        for i in 0..=MAX_ACTIVE {
            turn_down(&state, "host-session", i.to_string(), transfer_reason::BUSY).unwrap();
        }
        drop(occupied);
        let mut ids = Vec::new();
        for _ in 0..MAX_ACTIVE {
            let answer = timeout(Duration::from_secs(1), rx.recv()).await.unwrap();
            let Some(WireMessage::FileAccept {
                accepted: false,
                transfer_id,
                reason,
                ..
            }) = answer
            else {
                panic!("expected refusal");
            };
            assert_eq!(reason.as_deref(), Some(transfer_reason::BUSY));
            ids.push(transfer_id.parse::<usize>().unwrap());
        }
        ids.sort_unstable();
        assert_eq!(ids, (0..MAX_ACTIVE).collect::<Vec<_>>());
        assert!(timeout(Duration::from_secs(1), rx.recv()).await.is_err());

        let occupied = gate.tx.reserve().await.unwrap();
        turn_down(
            &state,
            "host-session",
            "expired".into(),
            transfer_reason::BUSY,
        )
        .unwrap();
        tokio::time::sleep(CONTROL_TIMEOUT + Duration::from_secs(1)).await;
        drop(occupied);
        turn_down(
            &state,
            "host-session",
            "fresh".into(),
            transfer_reason::BUSY,
        )
        .unwrap();
        assert_eq!(
            rx.try_recv().unwrap(),
            refusal("fresh".into(), transfer_reason::BUSY)
        );
        assert!(timeout(Duration::from_secs(1), rx.recv()).await.is_err());
    }

    #[test]
    fn a_request_needs_an_id_and_a_token_of_the_usual_length() {
        let valid = |id: usize, token: usize| {
            validate_ids(&Offer {
                id: "a".repeat(id),
                name: String::new(),
                size: 0,
                token: Zeroizing::new("b".repeat(token)),
                copy_path_to_clipboard: false,
            })
            .is_ok()
        };
        assert!(valid(32, 64) && valid(1, 32) && valid(128, 128));
        assert!(!valid(0, 64) && !valid(129, 64) && !valid(32, 31) && !valid(32, 129));
    }

    #[test]
    fn rejects_a_mismatched_or_unsafe_selection_and_never_relays_peer_text() {
        assert!(selection(offer("b", "normal.txt"), "a").is_err());
        assert!(selection(offer("a", r"C:\private.txt"), "a").is_err());
        let rejected = WireMessage::FileCancel {
            transfer_id: "a".into(),
            reason: "private information".into(),
        };
        assert_eq!(
            selection(rejected, "a").err().unwrap(),
            "Host file picker unavailable"
        );
        for (reason, code) in [
            ("Host file too large", "[td:file.hostTooLarge]"),
            ("Host file in use", "[td:file.hostInUse]"),
            ("Host file not local", "[td:file.hostNotLocal]"),
            ("Host file online only", "[td:file.hostOnlineOnly]"),
            // Only the exact words count, so nothing can be added to them.
            (r"Host file in use: C:\private.txt", "Host file picker"),
        ] {
            let error = safe_reason(reason);
            assert!(error.starts_with(code), "{error}");
            assert!(!error.contains("private"));
        }
    }

    #[tokio::test]
    async fn midstream_cancel_is_safe_and_bound_to_the_requested_transfer() {
        let (mut writer, mut reader) = tokio::io::duplex(MAX_OFFER);
        for (id, reason, error) in [
            ("a", "Host file unavailable", "Host file unavailable"),
            ("a", "private text", "Host file picker unavailable"),
            ("b", "Cancelled", "Invalid file frame"),
        ] {
            write(
                &mut writer,
                WireMessage::FileCancel {
                    transfer_id: id.into(),
                    reason: reason.into(),
                },
            )
            .await
            .unwrap();
            assert_eq!(
                read_chunk(&mut reader, Some("a"), 0, 1)
                    .await
                    .err()
                    .unwrap(),
                error
            );
        }
    }

    #[tokio::test]
    async fn auxiliary_offer_or_cancel_is_bound_to_the_requested_transfer() {
        let (mut writer, mut reader) = tokio::io::duplex(MAX_OFFER);
        write(&mut writer, offer("a", "질문리스트 10개.txt"))
            .await
            .unwrap();
        let (item, digest) = read_selection(&mut reader, "a").await.unwrap();
        assert_eq!(item.name, "질문리스트 10개.txt");
        assert_eq!(digest.len(), 64);
        write(
            &mut writer,
            WireMessage::FileCancel {
                transfer_id: "a".into(),
                reason: "Cancelled".into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            read_selection(&mut reader, "a").await.err().unwrap(),
            "Cancelled"
        );
    }
}

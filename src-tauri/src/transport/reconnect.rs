//! A viewer keeps the logical session and native windows while replacing its socket.
//! Resume credentials live only in this task and never cross the webview boundary.
use super::*;
use tokio::time::sleep;

const BACKOFF_MS: [u64; 5] = [500, 1000, 2000, 4000, 8000];
const AUTH_BUDGET: Duration = Duration::from_secs(5);
const RESTORE_BUDGET: Duration = Duration::from_secs(8);
const RETRY_BUDGET: Duration = Duration::from_secs(25);
type Ticket = Zeroizing<String>;

pub(super) struct ViewerLink {
    pub stream: TailnetTlsStream,
    pub rx: mpsc::Receiver<WireMessage>,
    pub motion: Arc<PointerMotion>,
    pub clip_rx: clipboard::Frames,
    pub verified: VerifiedPeer,
    pub ticket: Option<Ticket>,
    pub tagged: MultiMonitorChunkAssembler,
    pub requested: oneshot::Receiver<()>,
}

pub(super) fn accepted(
    response: WireMessage,
    negotiated: &[String],
) -> R<(String, Option<Ticket>)> {
    let WireMessage::AuthResponse {
        status,
        session_id,
        retry_after_secs,
        resume_token,
        ..
    } = handshake_response(response)?
    else {
        return Err("Connection declined".into());
    };
    let ticket = resume_token.map(Zeroizing::new);
    if status == AuthStatus::RateLimited {
        return Err(format!("Rate limited: {}s", retry_after_secs.unwrap_or(60)));
    }
    if status != AuthStatus::Accepted {
        return Err("Connection declined".into());
    }
    let remote = session_id
        .filter(|v| !v.is_empty() && v.len() <= 256)
        .ok_or("Invalid session")?;
    if ticket.is_some() && !negotiated.iter().any(|v| v == EXT_SESSION_RESUME) {
        return Err("Unexpected resume credential".into());
    }
    if ticket.as_ref().is_some_and(|t| {
        t.len() != 43
            || !t
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    }) {
        return Err("Invalid resume credential".into());
    }
    Ok((remote, ticket))
}

pub(super) async fn supervise(
    app: AppHandle,
    id: String,
    mut link: ViewerLink,
    capabilities: Vec<Capability>,
    mut stopped: oneshot::Receiver<()>,
) {
    loop {
        let ViewerLink {
            stream,
            rx,
            motion,
            clip_rx,
            verified,
            ticket,
            tagged,
            mut requested,
        } = link;
        let (mut reader, mut writer) = tokio::io::split(stream);
        let result = tokio::select! {
            biased;
            _=&mut stopped=> {
                shutdown(&mut writer).await;
                crate::commands::finish(&app,&id);
                return;
            }
            Ok(())=&mut requested=>Err(crate::viewer::SUBSCRIPTION_TIMEOUT.into()),
            r=reverify(verified)=>r,
            r=retry_keyframes(&app,&id)=>r,
            r=viewer_read(&app,&id,&mut reader,tagged)=>r,
            r=viewer_write(rx,motion,clip_rx,&mut writer, |message| {
                app.state::<AppState>().lock().is_ok_and(|mut inner| {
                    inner.session(&id).is_ok_and(|s| match message {
                        WireMessage::WindowMove { request } => crate::window_move::dispatch(s, request),
                        WireMessage::RememberDevice { .. } => crate::device_access::dispatch(s),
                        _ => false,
                    })
                })
            })=>r,
            _=async {
                let _=clipboard::watch(&app,&id,false).await;
                std::future::pending::<()>().await
            }=>unreachable!(),
        };
        let retryable = result.as_ref().err().is_some_and(|error| transient(error));
        if !retryable {
            shutdown(&mut writer).await;
        }
        // Never append Disconnect to a partially written frame on a broken socket.
        drop((reader, writer));
        let Some(ticket) = ticket.filter(|_| retryable) else {
            break;
        };
        let next = tokio::select! {
            biased;
            _=&mut stopped=>{crate::commands::finish(&app,&id);return;}
            result=timeout(RETRY_BUDGET,retry(&app,&id,&capabilities,ticket))=>result
        };
        match next {
            Ok(Ok(fresh)) => link = fresh,
            _ => break,
        }
    }
    if pause(&app, &id, 0).is_ok() && !has_windows(&app, &id) {
        crate::commands::finish(&app, &id);
    }
}
fn has_windows(app: &AppHandle, id: &str) -> bool {
    app.state::<AppState>()
        .lock()
        .is_ok_and(|s| s.viewer(id).is_ok_and(|v| !v.window_monitors.is_empty()))
}

fn pause(app: &AppHandle, id: &str, attempt: u8) -> R<SessionInfoDto> {
    let state = app.state::<AppState>();
    let info = {
        let mut inner = state.lock()?;
        let s = inner.session(id)?;
        s.suspend_viewer(attempt);
        s.info.clone()
    };
    if attempt <= 1 {
        state.transfers.stop_session(id);
    }
    session_changed(app, &info);
    Ok(info)
}

async fn retry(
    app: &AppHandle,
    id: &str,
    caps: &[Capability],
    mut ticket: Ticket,
) -> R<ViewerLink> {
    for (index, ms) in BACKOFF_MS.into_iter().enumerate() {
        pause(app, id, index as u8 + 1)?;
        if !has_windows(app, id) {
            return Err("No viewer windows".into());
        }
        sleep(Duration::from_millis(ms)).await;
        match resume(app, id, caps, &mut ticket).await {
            Ok(fresh) => return Ok(fresh),
            Err(error) if !transient(&error) => return Err(error),
            // Once transmitted, this credential cannot be presented again.
            _ if ticket.is_empty() => return Err("Resume request interrupted".into()),
            _ => continue,
        }
    }
    Err("Reconnect attempts exhausted".into())
}

fn rotate_ticket(
    response: WireMessage,
    offered: &[String],
    remote_id: &str,
    ticket: &mut Ticket,
) -> R<()> {
    let (remote, rotated) = accepted(response, offered)?;
    if remote != remote_id {
        return Err("Host session changed".into());
    }
    *ticket = rotated.ok_or("Missing rotated credential")?;
    Ok(())
}

// Only an explicit terminal failure should relinquish the host's grace slot.
// Dropping this future (including during a partial write) just closes the stream.
async fn finish_restore<S: AsyncWrite + Unpin, T>(
    stream: &mut S,
    result: Result<R<T>, tokio::time::error::Elapsed>,
) -> R<T> {
    let result = result.map_err(|_| crate::viewer::SUBSCRIPTION_TIMEOUT)?;
    if result.as_ref().is_err_and(|error| !transient(error)) {
        shutdown(stream).await;
    }
    result
}

// Capture IDs can be retired or reassigned while the transport is down. Only
// bind a previous window to a monitor with an unambiguous match on both sides.
fn restored_monitors(
    previous: &[MonitorInfo],
    fresh: &[MonitorInfo],
    prior_ids: &[u32],
) -> Vec<(u32, u32)> {
    let same = |a: &MonitorInfo, b: &MonitorInfo| {
        a.name == b.name
            && a.is_virtual == b.is_virtual
            && a.origin_x == b.origin_x
            && a.origin_y == b.origin_y
            && a.width == b.width
            && a.height == b.height
            && a.dpi_scale_percent == b.dpi_scale_percent
    };
    let mut result = Vec::new();
    for &id in prior_ids {
        let Some(old) = previous.iter().find(|m| m.id == id) else {
            continue;
        };
        if previous.iter().filter(|m| same(m, old)).count() != 1 {
            continue;
        }
        let mut matches = fresh.iter().filter(|m| same(m, old));
        if let (Some(current), None) = (matches.next(), matches.next()) {
            result.push((id, current.id));
        }
    }
    result
}

struct Authenticated {
    stream: TailnetTlsStream,
    verified: VerifiedPeer,
    old: SessionInfoDto,
    fresh: SessionInfoDto,
    path: std::path::PathBuf,
    expected: String,
}

async fn authenticate(
    app: &AppHandle,
    id: &str,
    caps: &[Capability],
    ticket: &mut Ticket,
) -> R<Authenticated> {
    let state = app.state::<AppState>();
    let (prior, (address, expected), remote_id, old) = {
        let inner = state.lock()?;
        let s = inner.viewer(id)?;
        (
            s.peer.clone().ok_or("Missing peer")?,
            s.endpoint.clone().ok_or("Missing endpoint")?,
            s.remote_id.clone(),
            s.info.clone(),
        )
    };
    let path = storage::pin_path(&storage::directory(app)?, &prior);
    storage::remember(&path, &expected, false)?;
    let ip = prior.tailscale_ip;
    let (mut stream, verified) =
        match TailnetTlsClient::connect_verified(address, Some(expected.clone())).await {
            Ok(s) => s,
            Err(TailnetError::Tls(e)) if e.contains("certificate fingerprint mismatch") => {
                let handle = app.clone();
                // Reporting may involve a separate probe. Do not allow that probe to
                // time out the attempt and accidentally retry a known pin mismatch.
                tokio::task::spawn_blocking(move || {
                    let _ = storage::report_mismatch(&handle, &path, address, &prior, &expected);
                });
                return Err("[td:tofu.mismatch] TLS fingerprint mismatch".into());
            }
            Err(TailnetError::PeerNotVerified(_) | TailnetError::VerificationExpired) => {
                return Err("Peer identity changed".into())
            }
            Err(_) => return Err("Connection closed".into()),
        };
    if verified.peer_id != prior.peer_id
        || verified.tailnet_name != prior.tailnet_name
        || verified.tailscale_ip != ip
        || verified.is_expired(now_unix()?)
    {
        return Err("Peer identity changed".into());
    }
    let mut capabilities = caps.to_vec();
    capabilities.retain(|c| *c != Capability::ViewOnly);
    if old.view_only {
        capabilities.push(Capability::ViewOnly);
    }
    let (extensions, extra_extensions) = split_extensions(&old.capabilities);
    write(
        &mut stream,
        WireMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_name: "TailnetDesk".into(),
            peer_id: String::new(),
            capabilities,
            extensions: extensions.clone(),
            extra_extensions: extra_extensions.clone(),
        },
    )
    .await?;
    let WireMessage::HelloAck {
        protocol_version,
        host_fingerprint_sha256,
        auth_modes,
        active_desktop,
        monitors,
        extensions: offered,
        extra_extensions: extra,
        ..
    } = handshake_response(auth_read(&mut stream).await?)?
    else {
        return Err("Resume hello rejected".into());
    };
    if protocol_version != PROTOCOL_VERSION
        || expected != host_fingerprint_sha256
        || active_desktop != DesktopKind::Default
        || !auth_modes.contains(&AuthMode::SessionResume)
        || offered != extensions
        || extra != extra_extensions
        || !offered.iter().any(|c| c == EXT_SESSION_RESUME)
    {
        return Err("Resume binding changed".into());
    }
    let mut fresh = info(
        id.into(),
        &verified,
        monitors,
        active_desktop,
        old.view_only,
        old.quality,
    )?;
    storage::remember(&path, &expected, false)?;
    write(
        &mut stream,
        WireMessage::AuthRequest {
            mode: AuthMode::SessionResume,
            pin_or_token: Some(std::mem::take(&mut **ticket)),
            requester_label: String::new(),
        },
    )
    .await?;
    rotate_ticket(auth_read(&mut stream).await?, &offered, &remote_id, ticket)?;
    fresh.capabilities.clone_from(&old.capabilities);
    Ok(Authenticated {
        stream,
        verified,
        old,
        fresh,
        path,
        expected,
    })
}

async fn resume(
    app: &AppHandle,
    id: &str,
    caps: &[Capability],
    ticket: &mut Ticket,
) -> R<ViewerLink> {
    let state = app.state::<AppState>();
    let Authenticated {
        mut stream,
        verified,
        old,
        fresh,
        path,
        expected,
    } = timeout(AUTH_BUDGET, authenticate(app, id, caps, ticket))
        .await
        .map_err(|_| "Connection closed")??;

    let restoration = timeout(RESTORE_BUDGET, async {
        let prior_ids = state.lock()?.viewer(id)?.info.open_monitor_ids.clone();
        let dynamic = fresh.capabilities.iter().any(|e| e == EXT_VIRTUAL_DISPLAY);
        let restored = restored_monitors(&old.monitors, &fresh.monitors, &prior_ids);
        let mut ids: Vec<_> = restored.iter().map(|&(_, new)| new).collect();
        if !dynamic && (ids.is_empty() || ids.len() != prior_ids.len()) {
            return Err("Monitor layout unavailable".into());
        }
        if ids.is_empty() && !fresh.monitors.is_empty() {
            if prior_ids.len() > 1 {
                ids.extend(fresh.monitors.iter().take(prior_ids.len()).map(|m| m.id));
            } else {
                ids.push(fresh.active_monitor_id);
            }
        }
        let requested_screens = fresh.monitors.clone();
        let mut staged = Session::new(fresh, None, oneshot::channel().0);
        // With no subscription ACK the normal reader owns the first privacy notice.
        if !staged.multi() || ids.is_empty() {
            staged.info.privacy_paused = old.privacy_paused;
        }
        write(
            &mut stream,
            WireMessage::SessionControl(ControlCommand::SetQuality {
                profile: old.quality,
                target_fps: old.target_fps,
            }),
        )
        .await?;
        let mut tagged = MultiMonitorChunkAssembler::default();
        if !ids.is_empty() {
            if staged.multi() {
                write(
                    &mut stream,
                    WireMessage::SessionControl(ControlCommand::SetActiveMonitors {
                        monitor_ids: ids.clone(),
                    }),
                )
                .await?;
                // Retained tagged video can span the subscription boundary.
                await_subscription(&mut stream, &ids, &mut tagged, &mut staged).await?;
                if !ids.contains(&staged.info.active_monitor_id) {
                    tagged.remove_monitor(staged.info.active_monitor_id);
                }
            } else {
                write(
                    &mut stream,
                    WireMessage::SessionControl(ControlCommand::SelectMonitor {
                        monitor_id: ids[0],
                    }),
                )
                .await?;
            }
            write(
                &mut stream,
                WireMessage::SessionControl(ControlCommand::RequestKeyframe),
            )
            .await?;
        }
        storage::remember(&path, &expected, false)?;
        Ok((prior_ids, requested_screens, restored, ids, staged, tagged))
    })
    .await;
    let (prior_ids, requested_screens, restored, ids, staged, tagged) =
        finish_restore(&mut stream, restoration).await?;
    let (tx, rx) = mpsc::channel(VIEWER_QUEUE_CAPACITY);
    let (clip_tx, clip_rx) = clipboard::channel();
    let (request, requested) = oneshot::channel();
    let (updated, closed, motion) = {
        let mut inner = state.lock()?;
        let s = inner.session(id)?;
        if s.info.state != "reconnecting" || s.window_monitors.is_empty() {
            return Err("Session ended".into());
        }
        if s.info.open_monitor_ids != prior_ids || requested_screens != staged.info.monitors {
            // The local or remote layout changed. Preserve the freshly rotated
            // credential and retry the remaining layout without Disconnect.
            return Err("Connection closed".into());
        }
        s.info.privacy_paused = staged.info.privacy_paused;
        s.info.host_curtain_active = staged.info.host_curtain_active;
        s.info.can_host_curtain = staged.info.can_host_curtain;
        s.info.host_curtain_reason = staged.info.host_curtain_reason;
        s.info.monitors = staged.info.monitors;
        s.info.active_desktop = staged.info.active_desktop;
        s.info.display_state = staged.info.display_state;
        s.info.uipi_blocked = staged.info.uipi_blocked;
        s.info.managed_virtual_ids = staged.info.managed_virtual_ids;
        s.info.can_add_virtual_display = staged.info.can_add_virtual_display;
        s.info.vdd_unavailable_reason = staged.info.vdd_unavailable_reason;
        s.winlogon_control = staged.winlogon_control;
        s.info.can_remove_virtual_display = staged.info.can_remove_virtual_display;
        s.display_epoch = staged.display_epoch;
        s.desktop_held.set(staged.desktop_held.get());
        s.reset_display();
        for tiles in s.window_monitors.values_mut() {
            *tiles = tiles
                .iter()
                .filter_map(|id| {
                    restored
                        .iter()
                        .find(|(old, _)| old == id)
                        .map(|&(_, new)| new)
                })
                .collect();
        }
        let closed = crate::viewer::reconcile_layout(s, &ids);
        if s.info.privacy_paused && !ids.is_empty() {
            s.restore_subscription = true;
            s.subscribed = staged.subscribed;
        }
        s.peer = Some(verified.clone());
        s.sender = Some(tx);
        s.clipboard = Some(clip_tx);
        s.request_reconnect = Some(request);
        s.info.state = "connected".into();
        s.info.reconnect_attempt = 0;
        (s.info.clone(), closed, s.motion.clone())
    };
    for label in closed {
        crate::viewer::destroy(app, &label);
    }
    session_changed(app, &updated);
    if updated.privacy_paused || old.privacy_paused {
        display::emit_privacy(app, id, updated.privacy_paused, staged.display_epoch);
    }
    if updated.can_host_curtain || updated.host_curtain_reason.is_some() {
        display::emit_viewers(
            app,
            id,
            "tailnet://host-curtain-changed",
            crate::display::HostCurtainStateDto {
                session_id: id.into(),
                active: updated.host_curtain_active,
                allowed: updated.can_host_curtain,
                reason: updated.host_curtain_reason.clone(),
            },
        );
    }
    Ok(ViewerLink {
        stream,
        rx,
        motion,
        clip_rx,
        verified,
        tagged,
        ticket: Some(std::mem::take(ticket)),
        requested,
    })
}

async fn await_subscription(
    reader: &mut (impl AsyncRead + AsyncWrite + Unpin),
    ids: &[u32],
    tagged: &mut MultiMonitorChunkAssembler,
    staged: &mut Session,
) -> R<()> {
    const MAX_REPLAYS: u8 = 3;
    let mut rejected = false;
    let mut acknowledged = None;
    let mut replayed_epoch = None;
    let mut replays = 0;
    loop {
        let limit = video_limit(staged.multi());
        let Some(bytes) = viewer_packet(reader, MAX_FRAME_PAYLOAD_BYTES, limit).await? else {
            continue;
        };
        if bytes[6] == FrameKind::Video as u8 {
            tagged
                .push_wire_frame(&bytes)
                .map_err(|_| "Invalid recovery frame")?;
            continue;
        }
        if bytes[6] == FrameKind::Clipboard as u8 {
            continue;
        }
        match decode_wire_message(&bytes)
            .map_err(|_| "Invalid resume response")?
            .0
        {
            WireMessage::Pong { .. } => continue,
            WireMessage::HostCurtainState {
                active,
                allowed,
                reason,
                ..
            } => {
                display::curtain(staged, active, allowed, reason)?;
            }
            WireMessage::HostPrivacyState { paused, epoch } => {
                display::privacy(staged, paused)?;
                if paused {
                    // Paused hosts intentionally discard SetActiveMonitors. Commit the
                    // authenticated socket now and replay after the shield is lifted.
                    *tagged = MultiMonitorChunkAssembler::default();
                    staged.display_epoch = staged.display_epoch.max(epoch);
                    return Ok(());
                }
            }
            msg @ (WireMessage::DesktopStateChanged { .. }
            | WireMessage::MonitorLayoutChanged { .. }
            | WireMessage::StateBarrier { .. }) => {
                if let Some(update) = display::transition(staged, msg)? {
                    if update.reset {
                        *tagged = MultiMonitorChunkAssembler::default();
                        acknowledged = None;
                    }
                    if let Some(ack) = update.ack {
                        write(reader, ack).await?;
                        acknowledged = Some(staged.display_epoch);
                    }
                }
            }
            WireMessage::ActiveMonitors {
                cause: MonitorChangeCause::Rejected,
                code: Some(ErrorCode::Unauthorized),
                ..
            } if replays < MAX_REPLAYS
                && !rejected
                && staged
                    .info
                    .capabilities
                    .iter()
                    .any(|e| e == EXT_DESKTOP_STATE) =>
            {
                rejected = true;
            }
            WireMessage::ActiveMonitors {
                monitor_ids,
                cause: MonitorChangeCause::Applied,
                ..
            } if monitor_ids == ids => return Ok(()),
            WireMessage::Error {
                code: ErrorCode::CaptureUnavailable,
                ..
            } => return Err("Connection closed".into()),
            _ => return Err("Monitor restore rejected".into()),
        }
        // Rejections can precede or follow the barrier. Consume each ACK epoch once.
        if rejected
            && acknowledged == Some(staged.display_epoch)
            && replayed_epoch != acknowledged
            && !staged.desktop_held.get()
        {
            write(
                reader,
                WireMessage::SessionControl(ControlCommand::SetActiveMonitors {
                    monitor_ids: ids.to_vec(),
                }),
            )
            .await?;
            replayed_epoch = acknowledged;
            replays += 1;
            rejected = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_remaps_host_ids_per_screen_and_discards_ambiguous_outputs() {
        let screen = |id, x| MonitorInfo {
            id,
            name: "same model".into(),
            width: 1920,
            height: 1080,
            origin_x: x,
            origin_y: 0,
            dpi_scale_percent: 125,
            is_virtual: false,
            is_primary: x == 0,
        };
        let before = [screen(0, -1920), screen(2, 0), screen(9, 1920)];
        let after = [screen(0, 0), screen(2, 1920), screen(4, -1920)];
        assert_eq!(
            restored_monitors(&before, &after, &[9, 0, 2]),
            [(9, 2), (0, 4), (2, 0)]
        );
        let mut changed = after.to_vec();
        changed[0].is_virtual = true;
        changed.push(screen(7, 1920));
        assert_eq!(restored_monitors(&before, &changed, &[9, 0, 2]), [(0, 4)]);
        assert_eq!(
            restored_monitors(&changed, &before, &[0, 2, 4, 7]),
            [(4, 0)]
        );
        assert!(restored_monitors(&before, &[], &[0, 2]).is_empty());
    }

    #[test]
    fn only_transport_losses_are_retryable_and_credentials_require_negotiation() {
        for message in [
            "Heartbeat lost",
            "Connection closed",
            "Truncated frame",
            "Send timeout",
            "Send failed",
        ] {
            assert!(transient(message));
        }
        for message in [
            "Invalid frame",
            "Peer identity changed",
            "TLS fingerprint mismatch",
            "Session ended",
            "Connection declined",
        ] {
            assert!(!transient(message));
        }
        let response = |status, token| WireMessage::AuthResponse {
            status,
            session_id: Some("remote".into()),
            retry_after_secs: None,
            reason: None,
            resume_token: token,
            remember_until_unix: None,
        };
        let offered = extensions();
        let valid = || Some("a".repeat(43));
        assert!(accepted(response(AuthStatus::Rejected, valid()), &offered).is_err());
        assert!(accepted(response(AuthStatus::Accepted, valid()), &[]).is_err());
        assert!(accepted(response(AuthStatus::Accepted, None), &[])
            .unwrap()
            .1
            .is_none());
        assert!(accepted(
            response(AuthStatus::Accepted, Some("!".repeat(43))),
            &offered
        )
        .is_err());
        assert!(accepted(response(AuthStatus::Accepted, valid()), &offered)
            .unwrap()
            .1
            .is_some());
        assert_eq!(BACKOFF_MS, [500, 1000, 2000, 4000, 8000]);
    }

    #[tokio::test(start_paused = true)]
    async fn subscription_timeout_keeps_rotated_ticket_and_sends_no_disconnect() {
        let (mut viewer, mut host) = tokio::io::duplex(2048);
        let mut ticket = Zeroizing::new(String::new());
        let mut staged = test_session();
        let mid = staged.info.active_monitor_id;
        let start = tokio::time::Instant::now();
        timeout(AUTH_BUDGET, async {
            sleep(AUTH_BUDGET - Duration::from_millis(1)).await;
            rotate_ticket(
                WireMessage::AuthResponse {
                    status: AuthStatus::Accepted,
                    session_id: Some("remote".into()),
                    retry_after_secs: None,
                    reason: None,
                    resume_token: Some("r".repeat(43)),
                    remember_until_unix: None,
                },
                &extensions(),
                "remote",
                &mut ticket,
            )
        })
        .await
        .unwrap()
        .unwrap();
        let mut tagged = MultiMonitorChunkAssembler::default();
        let result = timeout(
            RESTORE_BUDGET,
            await_subscription(&mut viewer, &[mid], &mut tagged, &mut staged),
        )
        .await;
        let error = finish_restore(&mut viewer, result).await.unwrap_err();
        assert_eq!(error, crate::viewer::SUBSCRIPTION_TIMEOUT);
        assert!(transient(&error));
        assert_eq!(*ticket, "r".repeat(43));
        assert!(start.elapsed() > AUTH_BUDGET + RESTORE_BUDGET - Duration::from_secs(1));
        drop(viewer);
        let mut bytes = vec![];
        host.read_to_end(&mut bytes).await.unwrap();
        assert!(bytes.is_empty());
    }

    #[tokio::test]
    async fn permanent_restore_rejection_releases_host_slot() {
        let (mut tx, mut rx) = tokio::io::duplex(2048);
        let result: R<()> =
            finish_restore(&mut tx, Ok(Err("Monitor restore rejected".into()))).await;
        assert!(result.is_err());
        let release = packet(&mut rx, 1024).await.unwrap();
        let close = packet(&mut rx, 1024).await.unwrap();
        assert_eq!(
            decode_wire_message(&release).unwrap().0,
            WireMessage::Input(InputEvent::ReleaseAllKeys)
        );
        assert!(matches!(
            decode_wire_message(&close).unwrap().0,
            WireMessage::SessionControl(ControlCommand::Disconnect { .. })
        ));
    }

    #[test]
    fn initial_and_resumed_auth_preserve_desktop_denial_without_peer_text() {
        for negotiated in [vec![], vec![EXT_SESSION_RESUME.to_owned()]] {
            let error = accepted(
                WireMessage::Error {
                    code: ErrorCode::DesktopAccessDenied,
                    message: "private".into(),
                },
                &negotiated,
            )
            .unwrap_err();
            assert!(error.starts_with("[td:desktop.unavailable]") && !error.contains("private"));
            assert!(!transient(&error));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn paused_multi_monitor_restore_finishes_before_any_ack_or_frame() {
        let (mut host, mut viewer) = tokio::io::duplex(4096);
        let mut staged = test_session();
        staged.info.capabilities = negotiate(&extensions(), &extra_extensions());
        for msg in [
            WireMessage::HostCurtainState {
                request_id: None,
                active: false,
                allowed: true,
                reason: None,
            },
            WireMessage::HostPrivacyState {
                paused: true,
                epoch: 4,
            },
        ] {
            write(&mut host, msg).await.unwrap();
        }
        let mut tagged = MultiMonitorChunkAssembler::default();
        timeout(
            Duration::from_millis(10),
            await_subscription(&mut viewer, &[0, 1], &mut tagged, &mut staged),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            staged.info.privacy_paused && staged.info.can_host_curtain && !staged.allows_input()
        );
        assert_eq!(staged.display_epoch, 4);
    }

    #[tokio::test]
    async fn resume_replays_only_on_fresh_ack_epochs_with_a_total_limit() {
        for epochs in [2, 4] {
            let (mut host, mut viewer) = tokio::io::duplex(16384);
            let mut staged = test_session();
            let mid = staged.info.active_monitor_id;
            let reject = || WireMessage::ActiveMonitors {
                monitor_ids: vec![mid],
                cause: MonitorChangeCause::Rejected,
                code: Some(ErrorCode::Unauthorized),
            };
            for epoch in 1..=epochs {
                write(
                    &mut host,
                    WireMessage::DesktopStateChanged {
                        epoch,
                        desktop: DesktopKind::Default,
                        controllable: true,
                        uipi_blocked: false,
                    },
                )
                .await
                .unwrap();
                if epoch == 1 {
                    write(&mut host, reject()).await.unwrap();
                }
                write(&mut host, WireMessage::StateBarrier { epoch })
                    .await
                    .unwrap();
                if epoch > 2 {
                    write(&mut host, reject()).await.unwrap();
                }
                if epoch == 1 {
                    // The next rejection races a duplicate barrier from the old epoch.
                    write(&mut host, reject()).await.unwrap();
                    write(&mut host, WireMessage::StateBarrier { epoch })
                        .await
                        .unwrap();
                }
            }
            write(
                &mut host,
                WireMessage::ActiveMonitors {
                    monitor_ids: vec![mid],
                    cause: MonitorChangeCause::Applied,
                    code: None,
                },
            )
            .await
            .unwrap();
            host.shutdown().await.unwrap();
            let result = await_subscription(
                &mut viewer,
                &[mid],
                &mut MultiMonitorChunkAssembler::default(),
                &mut staged,
            )
            .await;
            assert_eq!(result.is_ok(), epochs == 2);
            drop(viewer);
            let mut retries = vec![];
            let mut ack = 0;
            while let Ok(bytes) = packet(&mut host, 1024).await {
                match decode_wire_message(&bytes).unwrap().0 {
                    WireMessage::AckState { epoch } => ack = epoch,
                    WireMessage::SessionControl(ControlCommand::SetActiveMonitors {
                        monitor_ids,
                    }) => {
                        assert_eq!(monitor_ids, [mid]);
                        retries.push(ack);
                    }
                    _ => panic!("unexpected recovery message"),
                }
            }
            assert_eq!(retries, (1..=epochs.min(3)).collect::<Vec<_>>());
        }
    }

    #[tokio::test]
    async fn resume_acknowledges_winlogon_before_retrying_subscription() {
        let (mut host, mut viewer) = tokio::io::duplex(4096);
        let mut staged = test_session();
        let mid = staged.info.active_monitor_id;
        for msg in [
            WireMessage::DesktopStateChanged {
                epoch: 1,
                desktop: DesktopKind::Winlogon,
                controllable: true,
                uipi_blocked: false,
            },
            WireMessage::MonitorLayoutChanged {
                epoch: 1,
                monitors: staged.info.monitors.clone(),
                active_ids: vec![mid],
                availability: DisplayAvailability::Ready,
                managed_ids: vec![],
                can_add_virtual: false,
                can_remove_virtual: false,
                vdd_unavailable_reason: Some("policyDisabled".into()),
            },
            WireMessage::ActiveMonitors {
                monitor_ids: vec![mid],
                cause: MonitorChangeCause::Rejected,
                code: Some(ErrorCode::Unauthorized),
            },
            WireMessage::StateBarrier { epoch: 1 },
            WireMessage::ActiveMonitors {
                monitor_ids: vec![mid],
                cause: MonitorChangeCause::Applied,
                code: None,
            },
        ] {
            write(&mut host, msg).await.unwrap();
        }
        let mut tagged = MultiMonitorChunkAssembler::default();
        await_subscription(&mut viewer, &[mid], &mut tagged, &mut staged)
            .await
            .unwrap();
        assert!(staged.allows_input() && staged.winlogon_control);
        drop(viewer);
        let ack = packet(&mut host, 1024).await.unwrap();
        assert!(matches!(
            decode_wire_message(&ack).unwrap().0,
            WireMessage::AckState { epoch: 1 }
        ));
        let retry = packet(&mut host, 1024).await.unwrap();
        assert!(
            matches!(decode_wire_message(&retry).unwrap().0, WireMessage::SessionControl(ControlCommand::SetActiveMonitors { monitor_ids }) if monitor_ids == [mid])
        );
    }

    #[tokio::test]
    async fn recovery_ack_preserves_an_inflight_tagged_frame() {
        let frame = EncodedFrame {
            sequence: 1,
            monitor_id: 0,
            width: 16,
            height: 16,
            timestamp_ms: 1,
            codec: VideoCodec::DirtyRectBgraRaw,
            is_keyframe: true,
            rects: vec![DirtyRect {
                x: 0,
                y: 0,
                width: 16,
                height: 16,
                data_offset: 0,
                data_len: 1024,
            }],
            payload: vec![4; 1024],
        };
        let parts = split_encoded_frame_chunks_tagged(&frame, 256).unwrap();
        assert!(parts.len() > 1);
        let (mut tx, mut rx) = tokio::io::duplex(4096);
        tx.write_all(&parts[0]).await.unwrap();
        write(&mut tx, WireMessage::Pong { timestamp_ms: 42 })
            .await
            .unwrap();
        let ack = || WireMessage::ActiveMonitors {
            monitor_ids: vec![0, 2],
            cause: MonitorChangeCause::Applied,
            code: None,
        };
        write(&mut tx, ack()).await.unwrap();
        let mut tagged = MultiMonitorChunkAssembler::default();
        let mut staged = super::super::test_session();
        await_subscription(&mut rx, &[0, 2], &mut tagged, &mut staged)
            .await
            .unwrap();
        let mut decoded = None;
        for part in &parts[1..] {
            decoded = tagged.push_wire_frame(part).unwrap();
        }
        assert_eq!(decoded.unwrap().payload, frame.payload);
        write(&mut tx, ack()).await.unwrap();
        assert!(await_subscription(&mut rx, &[2], &mut tagged, &mut staged)
            .await
            .is_err());
    }
}

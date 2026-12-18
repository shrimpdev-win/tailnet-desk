mod display;
mod reconnect;
use crate::{
    clipboard,
    commands::{frame_ready, session_changed},
    state::*,
    storage,
};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tailnet_desk_input::{ClipboardImageData, ClipboardPayload};
use tailnet_desk_protocol::*;
use tailnet_desk_tailnet::{
    CliTailscaleClient, TailnetError, TailnetTlsClient, TailnetTlsStream, TailscaleClient,
    VerifiedPeer,
};
use tauri::{AppHandle, Emitter, Manager};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{mpsc, oneshot},
    time::{interval, timeout},
};
use zeroize::{Zeroize, Zeroizing};

const VIEWER_QUEUE_CAPACITY: usize = 256;
const VIEWER_IDLE: Duration = Duration::from_secs(30);
// Every negotiated multi-monitor video packet, fragmented or not, fits 16 KiB on the wire.
const MAX_TAGGED_VIDEO_BYTES: usize = 16 * 1024 - FRAME_HEADER_LEN;

fn video_limit(multi: bool) -> usize {
    if multi {
        MAX_TAGGED_VIDEO_BYTES
    } else {
        MAX_FRAME_PAYLOAD_BYTES
    }
}

// Only locally classified transport failures can enter the resume path.
pub(crate) fn transient(error: &str) -> bool {
    matches!(
        error,
        "Connection closed"
            | "Truncated frame"
            | "Send failed"
            | "Send timeout"
            | "Heartbeat lost"
            | "Peer verification unavailable"
            | crate::viewer::SUBSCRIPTION_TIMEOUT
            | "Frame timeout"
            | "Frame send failed"
    )
}

pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> R<T> + Send + 'static,
) -> R<T> {
    tauri::async_runtime::spawn_blocking(work)
        .await
        .map_err(|_| "Background task stopped")?
}

async fn read_header(
    reader: &mut (impl AsyncRead + Unpin),
) -> R<([u8; FRAME_HEADER_LEN], FrameHeader)> {
    let mut raw = [0; FRAME_HEADER_LEN];
    reader
        .read_exact(&mut raw)
        .await
        .map_err(|_| "Connection closed")?;
    let tagged = raw[7] & FRAME_FLAG_MONITOR_TAGGED != 0;
    let header = decode_frame_header_with_flags(&raw, tagged).map_err(|_| "Invalid frame")?;
    Ok((raw, header))
}

pub(crate) enum Packet {
    Plain(Vec<u8>),
    Sensitive(Zeroizing<Vec<u8>>),
}

impl Packet {
    fn new(bytes: Vec<u8>) -> Self {
        match bytes[6] {
            k if k == FrameKind::Video as u8
                || k == FrameKind::FileData as u8
                || k == FrameKind::Input as u8 =>
            {
                Self::Plain(bytes)
            }
            _ => Self::Sensitive(Zeroizing::new(bytes)),
        }
    }
}

impl std::ops::Deref for Packet {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Self::Plain(bytes) => bytes,
            Self::Sensitive(bytes) => bytes,
        }
    }
}

// The declared length is untrusted. A failed reservation must end this
// connection instead of aborting the process.
fn frame_buffer(raw: [u8; FRAME_HEADER_LEN], size: usize) -> R<Vec<u8>> {
    let total = FRAME_HEADER_LEN.checked_add(size).ok_or("Invalid frame")?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(total)
        .map_err(|_| "Frame allocation failed")?;
    bytes.extend_from_slice(&raw);
    bytes.resize(total, 0);
    Ok(bytes)
}

async fn read_body(
    reader: &mut (impl AsyncRead + Unpin),
    raw: [u8; FRAME_HEADER_LEN],
    size: usize,
    limit: usize,
) -> R<Packet> {
    if size == 0 || size > limit {
        return Err("Invalid frame".into());
    }
    let mut packet = Packet::new(frame_buffer(raw, size)?);
    let data: &mut [u8] = match &mut packet {
        Packet::Plain(bytes) => bytes,
        Packet::Sensitive(bytes) => bytes,
    };
    reader
        .read_exact(&mut data[FRAME_HEADER_LEN..])
        .await
        .map_err(|_| "Truncated frame".to_owned())?;
    Ok(packet)
}

pub(crate) async fn packet(reader: &mut (impl AsyncRead + Unpin), limit: usize) -> R<Packet> {
    let (raw, header) = read_header(reader).await?;
    read_body(reader, raw, header.payload_len as usize, limit).await
}

// Only authenticated desktop sockets may skip a clipboard frame. The header
// decoder already bounded its declared length by MAX_FRAME_PAYLOAD_BYTES.
pub(crate) async fn session_packet(
    reader: &mut (impl AsyncRead + Unpin),
    limit: usize,
) -> R<Option<Zeroizing<Vec<u8>>>> {
    // The local host reader retains its original guarded buffer contract.
    Ok(viewer_packet(reader, limit, usize::MAX)
        .await?
        .map(|packet| match packet {
            Packet::Plain(bytes) => Zeroizing::new(bytes),
            Packet::Sensitive(bytes) => bytes,
        }))
}

// Errors leave the body unread, so the caller must drop the connection.
async fn viewer_packet(
    reader: &mut (impl AsyncRead + Unpin),
    limit: usize,
    video_limit: usize,
) -> R<Option<Packet>> {
    let (raw, header) = read_header(reader).await?;
    let size = header.payload_len as usize;
    if header.kind == FrameKind::Clipboard && size == 0 {
        return Ok(None);
    }
    if header.kind == FrameKind::Clipboard
        && size + FRAME_HEADER_LEN > MAX_CLIPBOARD_TEXT_WIRE_BYTES
    {
        let mut scratch = Zeroizing::new(vec![0; 16 * 1024]);
        let mut remaining = size;
        while remaining > 0 {
            let n = remaining.min(scratch.len());
            reader
                .read_exact(&mut scratch[..n])
                .await
                .map_err(|_| "Truncated frame")?;
            remaining -= n;
        }
        return Ok(None);
    }
    let limit = if header.kind == FrameKind::Video {
        limit.min(video_limit)
    } else {
        limit
    };
    read_body(reader, raw, size, limit).await.map(Some)
}

// Call after TCI1 and video handling. Only a malformed clipboard JSON body
// is recoverable. Mismatched message kinds remain protocol violations.
pub(crate) fn session_message(bytes: &[u8]) -> R<Option<WireMessage>> {
    match decode_wire_message(bytes) {
        Ok((message, _)) => Ok(Some(message)),
        Err(ProtocolError::Serialization(_)) if bytes[6] == FrameKind::Clipboard as u8 => Ok(None),
        Err(_) => Err("Invalid message".into()),
    }
}

pub(crate) async fn auth_read(stream: &mut TailnetTlsStream) -> R<WireMessage> {
    let bytes = packet(stream, MAX_PRE_AUTH_PAYLOAD_BYTES).await?;
    decode_pre_auth_wire_message(&bytes)
        .map(|(m, _)| m)
        .map_err(|_| "Invalid authentication message".into())
}

pub(crate) async fn write(writer: &mut (impl AsyncWrite + Unpin), mut msg: WireMessage) -> R<()> {
    let bytes = encode_wire_message(&msg);
    if let WireMessage::AuthRequest {
        pin_or_token: Some(pin),
        ..
    }
    | WireMessage::AuthResponse {
        resume_token: Some(pin),
        ..
    }
    | WireMessage::HostFilePick { token: pin, .. }
    | WireMessage::FileOffer { token: pin, .. }
    | WireMessage::FileStreamAttach { token: pin, .. } = &mut msg
    {
        pin.zeroize();
    }
    let bytes = Packet::new(bytes.map_err(|_| "Cannot encode message")?);
    write_frame(writer, &bytes).await
}

pub(crate) async fn write_frame(writer: &mut (impl AsyncWrite + Unpin), bytes: &[u8]) -> R<()> {
    timeout(Duration::from_secs(5), async {
        writer.write_all(bytes).await?;
        writer.flush().await
    })
    .await
    .map_err(|_| "Send timeout")?
    .map_err(|_| "Send failed".into())
}

pub(crate) async fn shutdown(writer: &mut (impl AsyncWrite + Unpin)) {
    let _ = timeout(Duration::from_millis(800), async {
        let _ = write(writer, WireMessage::Input(InputEvent::ReleaseAllKeys)).await;
        let _ = write(
            writer,
            WireMessage::SessionControl(ControlCommand::Disconnect {
                reason: "Closed".into(),
            }),
        )
        .await;
        let _ = writer.shutdown().await;
    })
    .await;
}

fn verification_error(error: TailnetError) -> String {
    match error {
        TailnetError::TailscaleUnavailable(_) | TailnetError::Parse(_) => {
            "Peer verification unavailable"
        }
        _ => "Peer identity changed",
    }
    .into()
}

pub(crate) async fn reverify(peer: VerifiedPeer) -> R<()> {
    loop {
        tokio::time::sleep(Duration::from_secs(45)).await;
        let ip = peer.tailscale_ip;
        verify_with_retry(&peer, || {
            blocking(move || {
                CliTailscaleClient::new()
                    .verify_peer(ip)
                    .map_err(verification_error)
            })
        })
        .await?;
    }
}

async fn verify_with_retry<F: std::future::Future<Output = R<VerifiedPeer>>>(
    peer: &VerifiedPeer,
    mut verify: impl FnMut() -> F,
) -> R<()> {
    for delay in [0, 1, 2, 5] {
        if delay != 0 {
            tokio::time::sleep(Duration::from_secs(delay)).await;
        }
        let current = match verify().await {
            Ok(current) => current,
            Err(error) if error == "Peer verification unavailable" => continue,
            Err(error) => return Err(error),
        };
        if current.peer_id != peer.peer_id
            || current.tailnet_name != peer.tailnet_name
            || current.tailscale_ip != peer.tailscale_ip
            || current.is_expired(now_unix()?)
        {
            return Err("Peer identity changed".into());
        }
        return Ok(());
    }
    Err("Peer verification unavailable".into())
}

pub(crate) fn validate_monitors(monitors: &[MonitorInfo]) -> R<()> {
    if monitors.len() > 64
        || monitors.iter().enumerate().any(|(i, m)| {
            monitors[..i].iter().any(|old| old.id == m.id)
                || m.name.len() > 512
                || m.width == 0
                || m.height == 0
                || u64::from(m.width) * u64::from(m.height) > 33_554_432
                || m.origin_x.checked_add_unsigned(m.width).is_none()
                || m.origin_y.checked_add_unsigned(m.height).is_none()
        })
    {
        return Err("Unsupported monitor geometry".into());
    }
    Ok(())
}

pub(crate) fn info(
    id: String,
    peer: &VerifiedPeer,
    monitors: Vec<MonitorInfo>,
    active_desktop: DesktopKind,
    view_only: bool,
    quality: QualityProfile,
) -> R<SessionInfoDto> {
    validate_monitors(&monitors)?;
    let active_monitor_id = monitors
        .iter()
        .find(|m| m.is_primary)
        .or_else(|| monitors.first())
        .map_or(0, |m| m.id);
    let waiting = monitors.is_empty();
    Ok(SessionInfoDto {
        is_host: false,
        privacy_paused: false,
        host_curtain_active: false,
        can_host_curtain: false,
        host_curtain_reason: None,
        display_state: if waiting { "waitingDisplay" } else { "ready" }.into(),
        uipi_blocked: false,
        can_add_virtual_display: false,
        can_remove_virtual_display: false,
        managed_virtual_ids: vec![],
        vdd_unavailable_reason: None,
        session_id: id,
        peer_id: peer.peer_id.clone(),
        peer_name: peer.host_name.clone(),
        peer_ip: peer.tailscale_ip.to_string(),
        state: "connected".into(),
        view_only,
        quality,
        target_fps: 60,
        active_monitor_id,
        monitors,
        active_desktop,
        open_monitor_ids: vec![],
        window_monitors: Vec::new(),
        reconnect_attempt: 0,
        reconnect_max: 5,
        capabilities: vec![],
    })
}

pub(crate) fn viewer_capabilities(request: &ConnectRequestDto) -> Vec<Capability> {
    let mut capabilities = vec![
        Capability::DirtyRectBgra,
        Capability::DirtyRectZlib,
        Capability::ClipboardText,
        Capability::MultiMonitor,
    ];
    if request.h264_supported {
        capabilities.push(Capability::H264AnnexB);
    }
    if request.view_only {
        capabilities.push(Capability::ViewOnly);
    }
    capabilities
}

pub(crate) fn extensions() -> Vec<String> {
    [
        EXT_MULTI_MONITOR_STREAM,
        EXT_QUICK_ACTION_CHORD,
        EXT_FILE_TRANSFER,
        EXT_CLIPBOARD_IMAGE,
        EXT_CLIPBOARD_SYNC,
        EXT_SESSION_RESUME,
        EXT_DESKTOP_STATE,
        EXT_VIRTUAL_DISPLAY,
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

pub(crate) fn negotiated_extensions(offered: &[String]) -> Vec<String> {
    let mut result: Vec<_> = extensions()
        .into_iter()
        .filter(|e| offered.contains(e))
        .collect();
    if !result.iter().any(|e| e == EXT_DESKTOP_STATE)
        || !result.iter().any(|e| e == EXT_MULTI_MONITOR_STREAM)
    {
        result.retain(|e| e != EXT_VIRTUAL_DISPLAY);
    }
    result
}

pub(crate) fn extra_extensions() -> Vec<String> {
    vec![
        EXT_REMEMBER_DEVICE.into(),
        EXT_MOVE_WINDOW.into(),
        EXT_MOVE_FOREGROUND_WINDOW.into(),
        EXT_HOST_FILE_PICKER.into(),
        EXT_REMOTE_FILE_REVEAL.into(),
        EXT_DISPLAY_MODE.into(),
        EXT_HOST_CURTAIN.into(),
        EXT_HOST_PRIVACY_PAUSE.into(),
    ]
}

pub(crate) fn split_extensions(selected: &[String]) -> (Vec<String>, Vec<String>) {
    // Both lists are ordered. Resuming requires the original negotiated order.
    let extra = extra_extensions();
    selected
        .iter()
        .cloned()
        .partition(|name| !extra.contains(name))
}

pub(crate) fn negotiate(offered: &[String], extra: &[String]) -> Vec<String> {
    let mut selected = negotiated_extensions(offered);
    let mut extras = extra_extensions();
    extras.retain(|e| extra.contains(e));
    restrict_window_move_extensions(&selected, &mut extras);
    restrict_file_extensions(&selected, &mut extras);

    let has = |name: &str| selected.iter().any(|e| e == name);
    extras.retain(|e| match e.as_str() {
        EXT_DISPLAY_MODE => {
            has(EXT_DESKTOP_STATE) && has(EXT_MULTI_MONITOR_STREAM) && has(EXT_VIRTUAL_DISPLAY)
        }
        EXT_HOST_CURTAIN | EXT_HOST_PRIVACY_PAUSE => has(EXT_DESKTOP_STATE),
        _ => true,
    });
    selected.extend(extras);
    selected
}

fn handshake_response(message: WireMessage) -> R<WireMessage> {
    match message {
        WireMessage::Error {
            code: ErrorCode::DesktopAccessDenied,
            ..
        } => Err("[td:desktop.unavailable] Interactive desktop unavailable".into()),
        other => Ok(other),
    }
}

fn check_auth_mode(mode: AuthMode, modes: &[AuthMode]) -> R<()> {
    if modes == [AuthMode::SessionResume] {
        return Err("[td:session.reconnecting] Host is waiting for session recovery".into());
    }
    if modes.contains(&mode) {
        return Ok(());
    }
    // A locked service host cannot check a grant until the desktop is back.
    // A PIN-only challenge says nothing about the validity of that grant.
    if matches!(
        mode,
        AuthMode::HostApprovalPopup | AuthMode::RememberedDevice
    ) && modes.contains(&AuthMode::UnattendedPin)
        && !modes.contains(&AuthMode::HostApprovalPopup)
    {
        return Err(
            "[td:auth.pinRequired] Host is on the lock/sign-in screen; connect with unattended PIN"
                .into(),
        );
    }
    if mode == AuthMode::RememberedDevice {
        return Err(crate::device_access::REAUTHENTICATE.into());
    }
    Err("Host identity or authentication mode mismatch".into())
}

fn stage(app: &AppHandle, peer: &str, name: &str, secs: Option<u32>) {
    let mut payload = serde_json::json!({"peerId":peer,"stage":name});
    if let Some(secs) = secs {
        payload["timeoutSecs"] = secs.into();
    }
    let _ = app.emit_to("main", "tailnet://connect-stage", payload);
}

pub async fn connect(
    app: AppHandle,
    state: AppState,
    request: ConnectRequestDto,
) -> R<SessionInfoDto> {
    // An explicit new connection from the launcher replaces an expired session card.
    let stale = state
        .lock()?
        .viewers
        .values()
        .find(|s| s.info.peer_id == request.peer_id && s.info.state == "disconnected")
        .map(|s| s.info.session_id.clone());
    if let Some(id) = stale {
        crate::commands::finish(&app, &id);
    }
    let mut reservation = state.reserve_viewer(&request.peer_id)?;
    let cancelled = reservation.cancelled.take().ok_or("Connection cancelled")?;
    tokio::select! {
        biased;
        _=cancelled=>Err("Connection cancelled".into()),
        result=connect_reserved(app,state,request,reservation)=>result
    }
}

async fn connect_reserved(
    app: AppHandle,
    state: AppState,
    mut request: ConnectRequestDto,
    reservation: Reservation,
) -> R<SessionInfoDto> {
    stage(&app, &request.peer_id, "dialing", None);
    let port = request.port.unwrap_or(DEFAULT_PORT);
    let ip = peer_address(&request.peer_ip, port)?;
    let address = SocketAddr::from((ip, port));
    let (peer, local_id) = blocking(move || {
        CliTailscaleClient::new()
            .verify_peer_with_local_id(ip)
            .map_err(|e| e.to_string())
    })
    .await?;
    if peer.peer_id != request.peer_id || peer.tailscale_ip != ip || peer.is_expired(now_unix()?) {
        return Err("Unverified peer".into());
    }
    let mut pin = match request.mode {
        AuthMode::SessionResume => return Err("Resume requires an existing session".into()),
        AuthMode::HostApprovalPopup | AuthMode::RememberedDevice => None,
        AuthMode::UnattendedPin => Some(
            request
                .pin
                .take()
                .filter(|p| (6..=64).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()))
                .ok_or("Invalid PIN")?,
        ),
    };
    let path = storage::pin_path(&storage::directory(&app)?, &peer);
    if request.mode == AuthMode::RememberedDevice && !path.is_file() {
        return Err(crate::device_access::REAUTHENTICATE.into());
    }
    let copy = path.clone();
    stage(&app, &request.peer_id, "fingerprint", None);
    let owner = app
        .get_webview_window("main")
        .ok_or("Launcher required")?
        .hwnd()
        .map_err(|_| "Launcher required")?
        .0 as isize;
    let (expected, first_contact) =
        blocking(move || storage::fingerprint(&copy, address, owner)).await?;
    stage(&app, &request.peer_id, "handshaking", Some(10));
    let (mut stream, verified) = match TailnetTlsClient::connect_verified(
        address,
        Some(expected.clone()),
    )
    .await
    {
        Ok(s) => s,
        Err(TailnetError::Tls(reason)) if reason.contains("certificate fingerprint mismatch") => {
            let handle = app.clone();
            let reported = blocking(move || {
                storage::report_mismatch(&handle, &path, address, &peer, &expected)
            })
            .await?;
            return Err(if reported {
                "[td:tofu.mismatch] Host fingerprint changed. Verify the new fingerprint before reconnecting."
            } else {
                "[td:tofu.mismatch] TLS fingerprint mismatch. Connection refused."
            }
            .into());
        }
        Err(e) => return Err(e.to_string()),
    };
    if peer.peer_id != verified.peer_id
        || peer.tailnet_name != verified.tailnet_name
        || verified.tailscale_ip != ip
        || verified.is_expired(now_unix()?)
    {
        return Err("Peer changed".into());
    }
    let capabilities = viewer_capabilities(&request);
    // The host authenticates the socket peer. No client-supplied identity is authoritative.
    write(
        &mut stream,
        WireMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_name: "TailnetDesk".into(),
            peer_id: String::new(),
            capabilities: capabilities.clone(),
            extensions: extensions(),
            extra_extensions: extra_extensions(),
        },
    )
    .await?;
    let WireMessage::HelloAck {
        protocol_version,
        host_fingerprint_sha256,
        auth_modes,
        monitors,
        active_desktop,
        extensions: offered,
        extra_extensions: extra,
        ..
    } = handshake_response(
        timeout(Duration::from_secs(8), auth_read(&mut stream))
            .await
            .map_err(|_| "Hello timeout")??,
    )?
    else {
        return Err("Hello rejected".into());
    };
    if expected != host_fingerprint_sha256 {
        return Err("[td:tofu.mismatch] Host fingerprint changed".into());
    }
    if protocol_version != PROTOCOL_VERSION || active_desktop != DesktopKind::Default {
        return Err("Host identity or authentication mode mismatch".into());
    }
    check_auth_mode(request.mode, &auth_modes)?;
    // Retain the host's order. The service and GUI advertise different orders.
    let allowed = negotiate(&offered, &extra);
    let selected: Vec<_> = offered
        .into_iter()
        .chain(extra)
        .filter(|e| allowed.contains(e))
        .collect();
    if monitors.is_empty() && !selected.iter().any(|e| e == EXT_VIRTUAL_DISPLAY) {
        return Err("No monitor".into());
    }
    let supports_remember = selected.iter().any(|e| e == EXT_REMEMBER_DEVICE);
    let mut view_only_limit = request.mode == AuthMode::HostApprovalPopup && request.view_only;
    if request.mode == AuthMode::RememberedDevice {
        if !supports_remember || first_contact {
            return Err(crate::device_access::REAUTHENTICATE.into());
        }
        // Only read the credential after TLS, the verified peer, and the host's
        // advertised fingerprint and authentication modes have all matched.
        let (secret, restricted) = crate::device_access::proof(
            &path,
            &peer,
            local_id.as_deref(),
            &expected,
            request.view_only,
            now_unix()?,
        )?;
        pin = Some(secret);
        view_only_limit = restricted;
    }
    storage::remember(&path, &expected, first_contact)?;
    let mut info = info(
        reservation.id.clone(),
        &peer,
        monitors,
        active_desktop,
        request.view_only,
        state.lock()?.prefs.default_quality,
    )?;
    info.capabilities = selected;
    write(
        &mut stream,
        WireMessage::AuthRequest {
            mode: request.mode,
            pin_or_token: pin.map(|mut p| std::mem::take(&mut *p)),
            requester_label: String::new(),
        },
    )
    .await?;
    stage(
        &app,
        &request.peer_id,
        if request.mode == AuthMode::HostApprovalPopup {
            "approvalSent"
        } else if request.mode == AuthMode::RememberedDevice {
            "rememberVerifying"
        } else {
            "pinVerifying"
        },
        Some(if request.mode == AuthMode::HostApprovalPopup {
            30
        } else {
            36
        }),
    );
    let response = timeout(Duration::from_secs(36), auth_read(&mut stream))
        .await
        .map_err(|_| "Approval timed out")??;
    let remember_until = match &response {
        WireMessage::AuthResponse { status, .. }
            if request.mode == AuthMode::RememberedDevice && *status != AuthStatus::Accepted =>
        {
            return Err(crate::device_access::REAUTHENTICATE.into());
        }
        WireMessage::AuthResponse {
            remember_until_unix,
            ..
        } if supports_remember => *remember_until_unix,
        _ => None,
    };
    let (remote_id, ticket) = reconnect::accepted(response, &info.capabilities)?;
    let (clip_tx, clip_rx) = clipboard::channel();
    let (tx, rx) = mpsc::channel(VIEWER_QUEUE_CAPACITY);
    let (stop, stopped) = oneshot::channel();
    write(
        &mut stream,
        WireMessage::SessionControl(ControlCommand::SetQuality {
            profile: info.quality,
            target_fps: info.target_fps,
        }),
    )
    .await?;
    let mut session = Session::new(info.clone(), Some(tx), stop);
    session.remember.view_only = view_only_limit;
    if let Some(until) = remember_until {
        session.remember.set_offer(
            request.mode,
            &verified,
            local_id.as_deref(),
            &expected,
            until,
            info.view_only,
        );
    }
    let open_timeout = if session.remember.has_offer() { 55 } else { 15 };
    session.clipboard = Some(clip_tx);
    let (request, requested) = oneshot::channel();
    session.request_reconnect = ticket.as_ref().map(|_| request);
    session.remote_id = remote_id;
    session.peer = Some(verified.clone());
    session.endpoint = Some((address, expected));
    let motion = session.motion.clone();
    reservation.activate(session)?;
    stage(&app, &info.peer_id, "opening", Some(open_timeout));
    session_changed(&app, &info);
    let id = info.session_id.clone();
    let guard_app = app.clone();
    let guard_id = id.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(open_timeout.into())).await;
        let state = guard_app.state::<AppState>();
        let unopened = state.lock().is_ok_and(|s| {
            s.viewer(&guard_id)
                .is_ok_and(|v| v.window_monitors.is_empty())
        });
        if unopened {
            crate::commands::finish(&guard_app, &guard_id);
        }
    });
    let link = reconnect::ViewerLink {
        stream,
        rx,
        motion,
        clip_rx,
        verified,
        ticket,
        requested,
        tagged: MultiMonitorChunkAssembler::default(),
    };
    tokio::spawn(reconnect::supervise(app, id, link, capabilities, stopped));
    Ok(info)
}

pub(crate) async fn viewer_write(
    mut rx: mpsc::Receiver<WireMessage>,
    motion: Arc<PointerMotion>,
    mut frames: clipboard::Frames,
    writer: &mut (impl AsyncWrite + Unpin),
    dispatch: impl Fn(&WireMessage) -> bool,
) -> R<()> {
    let mut heartbeat = interval(Duration::from_millis(1500));
    loop {
        let msg = tokio::select! {
            biased;
            _=heartbeat.tick()=>WireMessage::Ping{timestamp_ms:now_unix()?*1000},
            msg=rx.recv()=>msg.ok_or("Sender closed")?,
            bytes=frames.recv()=>{
                let Some(bytes)=bytes.ok_or("Clipboard sender closed")?.into_wire() else {continue};
                write_frame(writer, &bytes).await?;
                continue;
            }
            _=motion.ready.notified()=>{
                let Some(event) = motion.take() else { continue };
                WireMessage::Input(event)
            }
        };
        if matches!(
            &msg,
            WireMessage::WindowMove { .. } | WireMessage::RememberDevice { .. }
        ) && !dispatch(&msg)
        {
            continue;
        }
        write(writer, msg).await?;
    }
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn idle_viewer_pings_every_1500_ms() {
    let (mut tx, mut rx) = tokio::io::duplex(1024);
    let (_keep, outgoing) = mpsc::channel(1);
    let motion = Arc::default();
    let (_keep_clip, frames) = clipboard::channel();
    let writer =
        tokio::spawn(
            async move { viewer_write(outgoing, motion, frames, &mut tx, |_| false).await },
        );
    let start = tokio::time::Instant::now();
    for elapsed in [0, 1500, 3000] {
        let frame = packet(&mut rx, 1024).await.unwrap();
        assert!(matches!(
            decode_wire_message(&frame).unwrap().0,
            WireMessage::Ping { .. }
        ));
        assert_eq!(start.elapsed(), Duration::from_millis(elapsed));
    }
    writer.abort();
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn viewer_drops_cancelled_commands_before_writing_and_keeps_the_channel_open() {
    let (mut writer, mut reader) = tokio::io::duplex(1024);
    let (queue, outgoing) = mpsc::channel(4);
    let motion = Arc::default();
    let (_keep_clip, frames) = clipboard::channel();
    let command = |request_id| WireMessage::WindowMove {
        request: WindowMoveRequest {
            request_id,
            epoch: 1,
            operation: WindowMoveOperation::Inspect { source_id: 0 },
        },
    };
    queue.try_send(command(1)).unwrap();
    queue
        .try_send(WireMessage::RememberDevice { digest: [7; 32] })
        .unwrap();
    queue.try_send(command(2)).unwrap();
    queue
        .try_send(WireMessage::SessionControl(ControlCommand::RequestKeyframe))
        .unwrap();
    let task = tokio::spawn(async move {
        viewer_write(
            outgoing,
            motion,
            frames,
            &mut writer,
            |msg| matches!(msg, WireMessage::WindowMove { request } if request.request_id == 2),
        )
        .await
    });
    for expected in [
        command(2),
        WireMessage::SessionControl(ControlCommand::RequestKeyframe),
    ] {
        let mut frame = packet(&mut reader, 1024).await.unwrap();
        if matches!(
            decode_wire_message(&frame).unwrap().0,
            WireMessage::Ping { .. }
        ) {
            frame = packet(&mut reader, 1024).await.unwrap();
        }
        assert_eq!(decode_wire_message(&frame).unwrap().0, expected);
    }
    task.abort();
}

// Recovery must not depend on another desktop change or a successful try_send.
async fn retry_keyframes(app: &AppHandle, id: &str) -> R<()> {
    let state = app.state::<AppState>();
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        state.lock()?.session(id)?.retry_keyframe();
    }
}

async fn viewer_read(
    app: &AppHandle,
    id: &str,
    reader: &mut (impl AsyncRead + Unpin),
    tagged: MultiMonitorChunkAssembler,
) -> R<()> {
    // Clipboard decoding and Win32 contention must not hold up video or heartbeats.
    let (inbox, mut incoming) = mpsc::channel(2);
    tokio::select! {
        result=read_packets(app,id,reader,inbox,tagged)=>result,
        _=async {
            while let Some(payload)=incoming.recv().await {
                let _=clipboard::receive(app,payload).await;
            }
            std::future::pending::<()>().await
        }=>unreachable!()
    }
}

async fn read_packets(
    app: &AppHandle,
    id: &str,
    reader: &mut (impl AsyncRead + Unpin),
    inbox: mpsc::Sender<clipboard::Incoming>,
    mut tagged: MultiMonitorChunkAssembler,
) -> R<()> {
    let mut assembler = FrameChunkAssembler::new(MAX_ASSEMBLED_BYTES);

    let state = app.state::<AppState>();
    let (multi, sync, images, remember, moves, desktop_held) = {
        let inner = state.lock()?;
        let session = inner.viewer(id)?;
        let supported = |name: &str| session.info.capabilities.iter().any(|c| c == name);
        (
            session.multi(),
            supported(EXT_CLIPBOARD_SYNC),
            supported(EXT_CLIPBOARD_IMAGE),
            supported(EXT_REMEMBER_DEVICE),
            supported(EXT_MOVE_WINDOW),
            session.desktop_held.clone(),
        )
    };
    let mut paused = state.lock()?.viewer(id)?.info.privacy_paused;
    let mut clipboard_images = images.then(ClipboardImageAssembler::new);
    loop {
        let next = viewer_packet(reader, MAX_FRAME_PAYLOAD_BYTES, video_limit(multi));
        let Some(bytes) = timeout(VIEWER_IDLE, next)
            .await
            .map_err(|_| "Heartbeat lost")??
        else {
            continue;
        };
        if is_clipboard_image_frame(&bytes) {
            if let Some(assembler) = clipboard_images.as_mut() {
                match assembler.push_wire_frame(&bytes) {
                    Ok(Some(img)) if sync => {
                        let payload = ClipboardPayload::Image(ClipboardImageData {
                            width: img.width,
                            height: img.height,
                            png_bytes: img.png_bytes,
                        });
                        if let Ok(item) = clipboard::Incoming::admit(&state, id, false, payload) {
                            let _ = inbox.try_send(item);
                        }
                    }
                    Ok(_) => {}
                    Err(_) => assembler.clear(),
                }
            }
            continue;
        }
        if bytes[6] == FrameKind::Video as u8 {
            if paused || desktop_held.get() {
                continue;
            }
            let received = tokio::time::Instant::now();
            let complete = if multi {
                tagged.push_wire_frame(&bytes)
            } else {
                assembler.push_wire_frame(&bytes)
            };
            if let Some(frame) = complete.map_err(|e| e.to_string())? {
                let mid = frame.monitor_id;
                {
                    let mut inner = state.lock()?;
                    let Some(s) = video_target(&mut inner, id, &frame, multi)? else {
                        continue;
                    };
                    if !s.admit_frame(mid, frame.sequence, frame.is_keyframe)? {
                        continue;
                    }
                }
                // Encoding copies the whole frame, so never do it under the state lock.
                let data = viewer_payload(&frame)?;
                let label = {
                    let mut inner = state.lock()?;
                    // A window command can change the layout while unlocked.
                    let Some(s) = video_target(&mut inner, id, &frame, multi)? else {
                        continue;
                    };
                    if !s.queue_received(mid, frame.sequence, frame.is_keyframe, data, received)?
                        || !s.info.open_monitor_ids.contains(&mid)
                    {
                        continue;
                    }
                    s.owner(mid).map(str::to_owned)
                };
                if let Some(label) = label {
                    let _ = frame_ready(app, id, &frame, label);
                }
            }
            continue;
        }
        let Some(message) = session_message(&bytes)? else {
            continue;
        };
        match message {
            msg @ (WireMessage::DisplayModes { .. }
            | WireMessage::DisplayModeResult { .. }
            | WireMessage::HostCurtainState { .. }
            | WireMessage::HostPrivacyState { .. }) => {
                if let WireMessage::HostPrivacyState { paused: value, .. } = &msg {
                    paused = *value;
                }
                if display::feature(app, id, msg)? {
                    assembler = FrameChunkAssembler::new(MAX_ASSEMBLED_BYTES);
                    tagged = MultiMonitorChunkAssembler::default();
                    if let Some(images) = clipboard_images.as_mut() {
                        images.clear();
                    }
                }
            }
            msg @ (WireMessage::DesktopStateChanged { .. }
            | WireMessage::MonitorLayoutChanged { .. }
            | WireMessage::StateBarrier { .. }
            | WireMessage::VirtualDisplayResult { .. }) => {
                if display::apply(app, id, msg).await? {
                    assembler = FrameChunkAssembler::new(MAX_ASSEMBLED_BYTES);
                    tagged = MultiMonitorChunkAssembler::default();
                    if let Some(images) = clipboard_images.as_mut() {
                        images.clear();
                    }
                }
            }
            WireMessage::WindowMoveResult { result } if moves => {
                crate::window_move::complete(state.lock()?.session(id)?, result);
            }
            WireMessage::RememberDeviceResult { expires_at_unix } if remember => {
                state
                    .lock()?
                    .session(id)?
                    .remember
                    .complete(expires_at_unix);
            }
            WireMessage::Pong { .. } => {}
            WireMessage::ActiveMonitors {
                monitor_ids,
                cause,
                code,
            } if multi => {
                let removed = {
                    let mut inner = state.lock()?;
                    let s = inner.session(id)?;
                    if s.info.state == "reconnecting" {
                        return Err(crate::viewer::SUBSCRIPTION_TIMEOUT.into());
                    }
                    if s.info.privacy_paused
                        || s.desktop_held.get()
                        || (s.restore_subscription
                            && s.change.is_none()
                            && cause == MonitorChangeCause::Applied)
                        || (s.change.is_none() && cause == MonitorChangeCause::Rejected)
                    {
                        continue;
                    }
                    let removed: Vec<_> = s
                        .subscribed
                        .iter()
                        .filter(|m| !monitor_ids.contains(m))
                        .copied()
                        .collect();
                    for mid in &removed {
                        tagged.remove_monitor(*mid);
                    }
                    s.apply_subscription(monitor_ids.clone())?;
                    if cause == MonitorChangeCause::Removed {
                        s.info
                            .monitors
                            .retain(|monitor| !removed.contains(&monitor.id));
                    } else {
                        let reply = s.change.take().ok_or("Unexpected monitor response")?;
                        let _ = reply.send(if cause == MonitorChangeCause::Applied {
                            Ok(monitor_ids.clone())
                        } else {
                            Err(format!("Monitor change rejected: {code:?}"))
                        });
                    }
                    removed
                };
                if cause == MonitorChangeCause::Removed {
                    for mid in removed {
                        crate::viewer::removed(app, id, mid);
                    }
                }
                display::emit_viewers(
                    app,
                    id,
                    "tailnet://active-monitors",
                    serde_json::json!({"sessionId":id,"monitorIds":monitor_ids,"cause":cause}),
                );
            }
            WireMessage::ClipboardText { text, .. } => {
                if sync && text.len() <= 1024 * 1024 && !text.is_empty() {
                    if let Ok(item) =
                        clipboard::Incoming::admit(&state, id, false, ClipboardPayload::Text(text))
                    {
                        let _ = inbox.try_send(item);
                    }
                }
            }
            WireMessage::ClipboardFiles { .. } => continue,
            msg @ (WireMessage::FileOffer { .. }
            | WireMessage::FileAccept { .. }
            | WireMessage::FileCancel { .. }
            | WireMessage::RevealReceivedFileResult { .. }
            | WireMessage::FileComplete { .. }) => {
                if crate::files::handle(app, id, msg).is_err() {
                    tracing::warn!("File transfer response rejected");
                }
            }
            WireMessage::Error {
                code: ErrorCode::CaptureUnavailable,
                ..
            } if multi => {
                if let Some(reply) = state.lock()?.session(id)?.change.take() {
                    let _ = reply.send(Err("Monitor layout unavailable".into()));
                }
            }
            WireMessage::Error { code, .. } => {
                let _=app.emit("tailnet://service-alert",serde_json::json!({"level":"warning","code":code,"message":"Remote operation rejected","sessionId":id}));
            }
            _ => return Err("Session ended".into()),
        }
    }
}

// None skips a late frame from a legacy host.
fn video_target<'a>(
    inner: &'a mut Inner,
    id: &str,
    frame: &EncodedFrame,
    multi: bool,
) -> R<Option<&'a mut Session>> {
    let s = inner.viewers.get_mut(id).ok_or("Session unavailable")?;
    let mid = frame.monitor_id;
    if !s.subscribed.contains(&mid) {
        // A pause can retire an in-flight subscription before its ACK. The
        // host may resume the previous stream first. Discard that keyframe
        // only during replay, and keep rejecting unknown outputs or sizes.
        if s.restore_subscription
            && s.subscribed.is_empty()
            && s.info
                .monitors
                .iter()
                .any(|m| m.id == mid && m.width == frame.width && m.height == frame.height)
        {
            return Ok(None);
        }
        if multi {
            return Err("Unsubscribed monitor".into());
        }
        return Ok(None);
    }
    if !s
        .info
        .monitors
        .iter()
        .any(|m| m.id == mid && m.width == frame.width && m.height == frame.height)
    {
        return Err("Frame geometry mismatch".into());
    }
    Ok(Some(s))
}

pub(crate) fn viewer_payload(frame: &EncodedFrame) -> R<Vec<u8>> {
    encode_video_payload(frame).map_err(|e| e.to_string())
}

#[cfg(test)]
mod clipboard_frame_tests {
    use super::*;

    #[test]
    fn only_video_file_and_input_skip_wiping() {
        for kind in [
            FrameKind::Control,
            FrameKind::Clipboard,
            FrameKind::Error,
            FrameKind::Heartbeat,
            FrameKind::Video,
            FrameKind::FileData,
            FrameKind::Input,
        ] {
            let mut bytes = vec![0; FRAME_HEADER_LEN];
            bytes[6] = kind as u8;
            assert_eq!(
                matches!(Packet::new(bytes), Packet::Plain(_)),
                matches!(
                    kind,
                    FrameKind::Video | FrameKind::FileData | FrameKind::Input
                )
            );
        }
    }

    #[tokio::test]
    async fn blocking_work_runs_off_the_async_thread() {
        let caller = std::thread::current().id();
        let worker = blocking(|| Ok(std::thread::current().id())).await.unwrap();
        assert_ne!(caller, worker);
    }

    fn header(size: usize) -> Vec<u8> {
        let mut frame = encode_wire_message(&WireMessage::ClipboardText {
            text: "test".into(),
            sequence: 1,
        })
        .unwrap();
        frame.truncate(FRAME_HEADER_LEN);
        frame[8..12].copy_from_slice(&(size as u32).to_be_bytes());
        frame
    }

    #[tokio::test]
    async fn viewer_discards_one_bad_clipboard_frame_and_preserves_images_and_heartbeat() {
        let size = MAX_FRAME_PAYLOAD_BYTES;
        let mut wire = header(size);
        wire.resize(FRAME_HEADER_LEN + size, b'x');
        wire.extend(header(0));
        wire.extend(header(1));
        wire.push(b'{');
        let image = encode_clipboard_image_chunks(7, 1, 1, b"\x89PNG\r\n\x1a\n").unwrap();
        wire.extend_from_slice(&image[0]);
        let pong = WireMessage::Pong { timestamp_ms: 123 };
        wire.extend(encode_wire_message(&pong).unwrap());
        let mut reader = wire.as_slice();
        assert!(session_packet(&mut reader, size).await.unwrap().is_none());
        assert!(session_packet(&mut reader, size).await.unwrap().is_none());
        let bad = session_packet(&mut reader, size).await.unwrap().unwrap();
        assert!(session_message(&bad).unwrap().is_none());
        let valid = session_packet(&mut reader, size).await.unwrap().unwrap();
        assert!(is_clipboard_image_frame(&valid));
        assert!(ClipboardImageAssembler::new()
            .push_wire_frame(&valid)
            .unwrap()
            .is_some());
        let next = session_packet(&mut reader, size).await.unwrap().unwrap();
        assert_eq!(session_message(&next).unwrap(), Some(pong));
        assert!(reader.is_empty());
    }

    #[tokio::test]
    async fn invalid_headers_and_truncated_drains_are_fatal() {
        for (i, value) in [(0, 0), (5, 255), (6, 255), (7, 1)] {
            let mut raw = header(2_500_001);
            raw[i] = value;
            assert_eq!(
                session_packet(&mut raw.as_slice(), MAX_FRAME_PAYLOAD_BYTES)
                    .await
                    .unwrap_err(),
                "Invalid frame"
            );
        }
        let too_large = header(MAX_FRAME_PAYLOAD_BYTES + 1);
        assert_eq!(
            session_packet(&mut too_large.as_slice(), MAX_FRAME_PAYLOAD_BYTES)
                .await
                .unwrap_err(),
            "Invalid frame"
        );
        let truncated = header(2_500_001);
        assert_eq!(
            session_packet(&mut truncated.as_slice(), 2_500_000)
                .await
                .unwrap_err(),
            "Truncated frame"
        );
        assert_eq!(
            packet(&mut truncated.as_slice(), MAX_PRE_AUTH_PAYLOAD_BYTES)
                .await
                .err()
                .unwrap(),
            "Invalid frame"
        );
        let mut malformed = header(1);
        malformed[6] = FrameKind::Control as u8;
        malformed.push(b'{');
        assert!(session_message(&malformed).is_err());
    }
}

#[cfg(test)]
mod video_receive_tests {
    use super::*;

    fn frame(sequence: u64, payload: usize, key: bool) -> EncodedFrame {
        EncodedFrame {
            sequence,
            monitor_id: 0,
            width: 16,
            height: 16,
            timestamp_ms: 1,
            codec: VideoCodec::H264AnnexB,
            is_keyframe: key,
            rects: vec![],
            payload: vec![7; payload],
        }
    }

    #[test]
    fn early_keyframe_during_privacy_replay_is_discarded_until_ack() {
        let state = AppState::default();
        let mut inner = state.lock().unwrap();
        let mut s = test_session();
        s.subscribed.clear();
        s.restore_subscription = true;
        inner.viewers.insert("viewer".into(), s);
        let mut early = frame(1, 1, true);
        assert!(video_target(&mut inner, "viewer", &early, true)
            .unwrap()
            .is_none());
        early.monitor_id = 7;
        assert!(video_target(&mut inner, "viewer", &early, true).is_err());
        early.monitor_id = 0;
        inner.session("viewer").unwrap().restore_subscription = false;
        assert!(video_target(&mut inner, "viewer", &early, true).is_err());
        inner
            .session("viewer")
            .unwrap()
            .apply_subscription(vec![0])
            .unwrap();
        assert!(video_target(&mut inner, "viewer", &early, true)
            .unwrap()
            .is_some());
    }

    fn declared(size: usize) -> Vec<u8> {
        let mut wire = split_encoded_frame_chunks(&frame(1, 1, true), usize::MAX)
            .unwrap()
            .remove(0);
        wire[8..12].copy_from_slice(&(size as u32).to_be_bytes());
        wire.truncate(FRAME_HEADER_LEN);
        wire
    }

    async fn read(mut wire: &[u8], multi: bool) -> R<Option<Packet>> {
        viewer_packet(&mut wire, MAX_FRAME_PAYLOAD_BYTES, video_limit(multi)).await
    }

    #[tokio::test]
    async fn negotiated_video_length_is_rejected_before_the_body_is_read() {
        let mut wire = declared(MAX_TAGGED_VIDEO_BYTES + 1);
        wire.resize(FRAME_HEADER_LEN + MAX_TAGGED_VIDEO_BYTES + 1, 0);
        let mut reader = wire.as_slice();
        let result = viewer_packet(&mut reader, MAX_FRAME_PAYLOAD_BYTES, video_limit(true)).await;
        assert_eq!(result.err().unwrap(), "Invalid frame");
        assert_eq!(reader.len(), MAX_TAGGED_VIDEO_BYTES + 1);
        // The legacy limit still accepts the same packet.
        assert!(read(&wire, false).await.unwrap().is_some());
        assert_eq!(
            read(&declared(MAX_FRAME_PAYLOAD_BYTES + 1), false)
                .await
                .err()
                .unwrap(),
            "Invalid frame"
        );
        // Only video is bound by the chunk size.
        let text = encode_wire_message(&WireMessage::ClipboardText {
            text: "x".repeat(32 * 1024),
            sequence: 1,
        })
        .unwrap();
        assert!(read(&text, true).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn whole_and_fragmented_multi_monitor_video_pass() {
        for payload in [100, 40_000] {
            let sent = frame(1, payload, true);
            let parts = split_encoded_frame_chunks_tagged(&sent, usize::MAX).unwrap();
            assert_eq!(parts.len() == 1, payload == 100);
            let wire = parts.concat();
            let mut reader = wire.as_slice();
            let mut assembler = MultiMonitorChunkAssembler::default();
            let mut complete = None;
            while !reader.is_empty() {
                let packet = viewer_packet(&mut reader, MAX_FRAME_PAYLOAD_BYTES, video_limit(true))
                    .await
                    .unwrap()
                    .unwrap();
                complete = assembler.push_wire_frame(&packet).unwrap();
            }
            assert_eq!(complete, Some(sent));
        }
    }

    #[tokio::test]
    async fn truncated_video_and_impossible_reservations_are_errors() {
        let mut wire = declared(100);
        wire.resize(FRAME_HEADER_LEN + 99, 0);
        for multi in [false, true] {
            assert_eq!(read(&wire, multi).await.err().unwrap(), "Truncated frame");
        }
        let raw = [0; FRAME_HEADER_LEN];
        assert_eq!(frame_buffer(raw, usize::MAX).unwrap_err(), "Invalid frame");
        assert_eq!(
            frame_buffer(raw, usize::MAX - FRAME_HEADER_LEN).unwrap_err(),
            "Frame allocation failed"
        );
        assert_eq!(frame_buffer(raw, 3).unwrap().len(), FRAME_HEADER_LEN + 3);
    }

    #[test]
    fn deltas_nobody_can_use_are_refused_before_encoding() {
        let mut session = test_session();
        // No window yet: keep the keyframe for it, but not the deltas.
        assert!(session.admit_frame(0, 1, true).unwrap());
        assert!(session
            .queue_received(0, 1, true, vec![1], tokio::time::Instant::now())
            .unwrap());
        assert!(!session.admit_frame(0, 2, false).unwrap());
        session.info.open_monitor_ids = vec![0];
        // The dropped delta broke the chain until another keyframe arrives.
        assert!(!session.admit_frame(0, 3, false).unwrap());
        assert!(session.admit_frame(0, 4, true).unwrap());
        assert!(session
            .queue_received(0, 4, true, vec![1], tokio::time::Instant::now())
            .unwrap());
        assert!(session.admit_frame(0, 5, false).unwrap());
        // test_session negotiates multi-monitor, where sequences are continuous.
        assert!(!session.admit_frame(0, 7, false).unwrap());
    }
}

#[cfg(test)]
fn test_peer() -> VerifiedPeer {
    VerifiedPeer {
        peer_id: "node".into(),
        host_name: "pc".into(),
        dns_name: "pc.office".into(),
        tailnet_name: "office".into(),
        tailscale_ip: "100.65.2.3".parse().unwrap(),
        verified_at_unix: now_unix().unwrap(),
        ttl_secs: 180,
    }
}

#[cfg(test)]
pub(crate) fn test_session() -> Session {
    use tailnet_desk_capture::{FrameSource, MockFrameSource};
    let monitors = MockFrameSource::new(16, 16).list_monitors().unwrap();
    let mut data = info(
        "viewer".into(),
        &test_peer(),
        monitors,
        DesktopKind::Default,
        false,
        QualityProfile::Auto,
    )
    .unwrap();
    data.capabilities = extensions();
    Session::new(data, None, oneshot::channel().0)
}

#[cfg(test)]
mod handshake_tests {
    use super::*;

    #[test]
    fn picker_and_reveal_require_file_transfer_and_desktop_state() {
        let extra = [
            EXT_HOST_FILE_PICKER.to_owned(),
            EXT_REMOTE_FILE_REVEAL.to_owned(),
        ];
        for parent in [EXT_FILE_TRANSFER, EXT_DESKTOP_STATE] {
            let only = [parent.to_string()];
            assert_eq!(negotiate(&only, &extra), only);
        }
        let both = [EXT_FILE_TRANSFER.into(), EXT_DESKTOP_STATE.into()];
        for ext in &extra {
            assert!(negotiate(&both, &extra).contains(ext));
            assert!(!negotiate(&both, &[]).contains(ext));
        }
    }

    #[test]
    fn window_move_preserves_legacy_handshakes_and_requires_an_epoch() {
        let legacy = extensions();
        let extra = extra_extensions();
        assert_eq!(legacy.len(), 8);
        assert!(!legacy.iter().any(|e| e == EXT_MOVE_WINDOW));
        assert_eq!(negotiate(&legacy, &[]), legacy);
        let full = negotiate(&legacy, &extra);
        assert!(full.iter().any(|e| e == EXT_MOVE_FOREGROUND_WINDOW));
        assert_eq!(split_extensions(&full), (legacy.clone(), extra.clone()));
        assert_eq!(
            negotiate(&legacy, &[EXT_MOVE_FOREGROUND_WINDOW.into()]),
            legacy
        );
        let only_move = [EXT_MOVE_WINDOW.to_owned()];
        let selected = negotiate(&legacy, &only_move);
        assert!(selected.iter().any(|e| e == EXT_MOVE_WINDOW));
        assert!(!selected.iter().any(|e| e == EXT_MOVE_FOREGROUND_WINDOW));
        assert!(!selected.iter().any(|e| e == EXT_REMEMBER_DEVICE));
        for omitted in [EXT_DESKTOP_STATE, EXT_MULTI_MONITOR_STREAM] {
            let base = legacy
                .iter()
                .filter(|s| *s != omitted)
                .cloned()
                .collect::<Vec<_>>();
            assert!(!negotiate(&base, &extra)
                .iter()
                .any(|s| s == EXT_MOVE_WINDOW || s == EXT_MOVE_FOREGROUND_WINDOW));
        }
    }

    #[test]
    fn file_transfer_remains_available_without_remote_file_copy() {
        let legacy = extensions();
        assert!(legacy.iter().any(|e| e == EXT_FILE_TRANSFER));
        assert_eq!(legacy.len(), 8);
        assert!(extra_extensions().iter().any(|e| e == EXT_REMEMBER_DEVICE));
        let mixed = [
            EXT_VIRTUAL_DISPLAY,
            EXT_REMEMBER_DEVICE,
            EXT_SESSION_RESUME,
            EXT_DESKTOP_STATE,
        ]
        .map(str::to_owned);
        let (base, extra) = split_extensions(&mixed);
        assert_eq!(
            base,
            [EXT_VIRTUAL_DISPLAY, EXT_SESSION_RESUME, EXT_DESKTOP_STATE]
        );
        assert_eq!(extra, [EXT_REMEMBER_DEVICE]);
        let obsolete = ["filePull".into()];
        assert_eq!(negotiate(&legacy, &obsolete), legacy);
        assert!(negotiate(&obsolete, &obsolete).is_empty());
        assert_eq!(split_extensions(&legacy), (legacy, Vec::new()));
    }

    #[test]
    fn lock_screen_errors_are_actionable_and_redacted() {
        for mode in [AuthMode::HostApprovalPopup, AuthMode::RememberedDevice] {
            assert!(check_auth_mode(mode, &[AuthMode::UnattendedPin])
                .unwrap_err()
                .starts_with("[td:auth.pinRequired]"));
        }
        assert_eq!(
            check_auth_mode(
                AuthMode::RememberedDevice,
                &[AuthMode::HostApprovalPopup, AuthMode::UnattendedPin]
            )
            .unwrap_err(),
            crate::device_access::REAUTHENTICATE
        );
        assert!(check_auth_mode(
            AuthMode::HostApprovalPopup,
            &[AuthMode::SessionResume, AuthMode::HostApprovalPopup]
        )
        .is_ok());
        let error = handshake_response(WireMessage::Error {
            code: ErrorCode::DesktopAccessDenied,
            message: "private".into(),
        })
        .unwrap_err();
        assert!(error.starts_with("[td:desktop.unavailable]") && !error.contains("private"));
    }

    #[tokio::test(start_paused = true)]
    async fn exhausted_cli_checks_allow_resume_but_expired_keys_do_not() {
        let peer = test_peer();
        let start = tokio::time::Instant::now();
        let error = verify_with_retry(&peer, || {
            std::future::ready(Err(verification_error(TailnetError::TailscaleUnavailable(
                "timeout".into(),
            ))))
        })
        .await
        .unwrap_err();
        assert_eq!(error, "Peer verification unavailable");
        assert!(transient(&error));
        let mut expired = peer.clone();
        expired.ttl_secs = 0;
        for result in [
            Ok(expired),
            Err(verification_error(TailnetError::PeerNotVerified(
                "expired".into(),
            ))),
            Err(verification_error(TailnetError::VerificationExpired)),
        ] {
            let error = verify_with_retry(&peer, || std::future::ready(result.clone()))
                .await
                .unwrap_err();
            assert_eq!(error, "Peer identity changed");
            assert!(!transient(&error));
        }
        assert_eq!(start.elapsed(), Duration::from_secs(8));
    }

    #[tokio::test(start_paused = true)]
    async fn transient_peer_checks_retry_but_identity_mismatch_is_immediate() {
        let peer = test_peer();
        let mut attempts = 0;
        let start = tokio::time::Instant::now();
        verify_with_retry(&peer, || {
            attempts += 1;
            std::future::ready(if attempts == 4 {
                Ok(peer.clone())
            } else {
                Err(verification_error(TailnetError::TailscaleUnavailable(
                    "timeout".into(),
                )))
            })
        })
        .await
        .unwrap();
        assert_eq!(start.elapsed(), Duration::from_secs(8));
        for i in 0..3 {
            let mut other = peer.clone();
            match i {
                0 => other.peer_id.push('x'),
                1 => other.tailnet_name.push('x'),
                _ => other.tailscale_ip = "100.65.2.4".parse().unwrap(),
            }
            assert!(
                verify_with_retry(&peer, || std::future::ready(Ok(other.clone())))
                    .await
                    .is_err()
            );
        }
        assert_eq!(start.elapsed(), Duration::from_secs(8));
    }
}

#[test]
fn privacy_and_mode_extensions_use_only_extra_slots_and_require_their_parents() {
    let base = extensions();
    let extra = extra_extensions();
    assert!(base.len() <= 8 && extra.len() <= 16);
    for name in [EXT_HOST_PRIVACY_PAUSE, EXT_HOST_CURTAIN, EXT_DISPLAY_MODE] {
        assert!(!base.iter().any(|v| v == name));
        assert!(extra.iter().any(|v| v == name));
    }
    assert_eq!(
        split_extensions(&negotiate(&base, &extra)),
        (base.clone(), extra.clone())
    );
    for parent in [
        EXT_DESKTOP_STATE,
        EXT_MULTI_MONITOR_STREAM,
        EXT_VIRTUAL_DISPLAY,
    ] {
        let mut offered = base.clone();
        offered.retain(|v| v != parent);
        let selected = negotiate(&offered, &extra);
        assert!(!selected.iter().any(|v| v == EXT_DISPLAY_MODE));
        for name in [EXT_HOST_CURTAIN, EXT_HOST_PRIVACY_PAUSE] {
            assert_eq!(
                selected.iter().any(|v| v == name),
                parent != EXT_DESKTOP_STATE
            );
        }
    }
}

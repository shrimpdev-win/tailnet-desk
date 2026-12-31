//! Active host session loops: desktop/UAC supervisor, dedicated input thread,
//! control reader, VDD management, and peer re-verification.
use super::{
    clipboard::{watch_clipboard, ClipboardWorker, OutboundClipBatch, QueueError},
    files::{handle_file_offer, refuse_file, FileTransferRegistry, IncomingOffer},
    refusals::{AskedAt, Refusals},
    video::{
        spawn_capture_thread, video_channel, write_session_packets, CaptureCommand, CaptureParams,
        VideoBridge,
    },
    WorkerState,
};
use crate::{
    clipboard_commit::{ends_image, may_paste, PasteKeys, COMMIT_WAIT},
    pointed::Pointed,
    query_active_input_desktop, send_sas, store,
};
use std::{
    collections::VecDeque,
    future::Future,
    net::Ipv4Addr,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};
use tailnet_desk_capture::{
    cover::WatchedCover, memory, probe_display_inventory, vdd_control, MultiMonitorCaptureManager,
    VirtualDisplayStatus,
};
use tailnet_desk_input::{
    clipboard_sequence, ClipboardImageData, ClipboardPayload, InputInjector, PendingReleaseQueue,
    VirtualDesktopBounds, Win32InputInjector,
};
use tailnet_desk_protocol::recovery::*;
use tailnet_desk_protocol::{
    clipboard_answer, decode_frame_header_with_flags, decode_pre_auth_wire_message,
    decode_wire_message, encode_wire_message, is_clipboard_image_frame, is_forbidden_key_chord,
    Capability, ClipboardImageAssembler, ControlCommand, DesktopKind, DisplayAvailability,
    ErrorCode, FrameHeader, FrameKind, InputEvent, KeyChordStep, MonitorChangeCause, MonitorInfo,
    MouseButtonKind, ProtocolError, ServiceHostOptions, ServiceHostSession, WireMessage,
    EXT_CLIPBOARD_IMAGE, EXT_CLIPBOARD_SYNC, EXT_DESKTOP_STATE, EXT_FILE_TRANSFER,
    EXT_MULTI_MONITOR_STREAM, EXT_QUICK_ACTION_CHORD, EXT_SUPPRESS_EDGE_SNAP, EXT_VIRTUAL_DISPLAY,
    FRAME_FLAG_MONITOR_TAGGED, FRAME_HEADER_LEN, MAX_CLIPBOARD_TEXT_WIRE_BYTES,
    MAX_PRE_AUTH_PAYLOAD_BYTES,
};
use tailnet_desk_tailnet::{
    CliTailscaleClient, TailnetError, TailscaleClient, VerifiedPeer, BACKGROUND_CLI_TIMEOUT,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{mpsc, oneshot, watch},
    time::{timeout, timeout_at, Instant},
};
use zeroize::{Zeroize, Zeroizing};

pub(super) const HOST_SOFT_IDLE: Duration = Duration::from_secs(3);
pub(super) const HOST_IDLE: Duration = Duration::from_secs(30);
const MAX_CONTROL_READ_BYTES: usize = 2_500_000;

pub(super) use crate::now_unix;

pub(crate) fn is_desktop_controllable(desktop: DesktopKind, allow_uac: bool) -> bool {
    match desktop {
        DesktopKind::Default => true,
        DesktopKind::Winlogon => allow_uac,
        DesktopKind::ScreenSaver | DesktopKind::Unknown => false,
    }
}

pub(super) fn validate_monitors(monitors: &[MonitorInfo]) -> Result<(), String> {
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

async fn read_raw_header(
    reader: &mut (impl AsyncRead + Unpin),
) -> Result<[u8; FRAME_HEADER_LEN], String> {
    let mut raw = [0u8; FRAME_HEADER_LEN];
    reader
        .read_exact(&mut raw)
        .await
        .map_err(|_| CONNECTION_CLOSED.to_owned())?;
    Ok(raw)
}

fn parse_header(raw: [u8; FRAME_HEADER_LEN]) -> Result<FrameHeader, ProtocolError> {
    decode_frame_header_with_flags(&raw, raw[7] & FRAME_FLAG_MONITOR_TAGGED != 0)
}

pub(super) enum Packet {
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

async fn read_body(
    reader: &mut (impl AsyncRead + Unpin),
    raw: [u8; FRAME_HEADER_LEN],
    size: usize,
    limit: usize,
    allocation_failed: impl FnOnce(),
) -> Result<Packet, String> {
    if size == 0 || size > limit {
        return Err("Invalid frame".into());
    }
    let total = FRAME_HEADER_LEN.checked_add(size).ok_or("Invalid frame")?;
    let mut bytes = Vec::new();
    // The body is still on the wire. Fail this connection rather than
    // interpreting its contents as a new header or aborting the worker.
    bytes.try_reserve_exact(total).map_err(|_| {
        allocation_failed();
        "Frame allocation failed"
    })?;
    bytes.extend_from_slice(&raw);
    bytes.resize(total, 0);
    let mut packet = Packet::new(bytes);
    let data: &mut [u8] = match &mut packet {
        Packet::Plain(bytes) => bytes,
        Packet::Sensitive(bytes) => bytes,
    };
    reader
        .read_exact(&mut data[FRAME_HEADER_LEN..])
        .await
        .map_err(|_| TRUNCATED_FRAME.to_owned())?;
    Ok(packet)
}

pub(super) async fn read_packet(
    reader: &mut (impl AsyncRead + Unpin),
    limit: usize,
) -> Result<Packet, String> {
    let raw = read_raw_header(reader).await?;
    let header = parse_header(raw).map_err(|_| "Invalid frame".to_owned())?;
    read_body(
        reader,
        raw,
        header.payload_len as usize,
        limit,
        memory::allocation_failed,
    )
    .await
}

pub(super) async fn read_pre_auth(
    reader: &mut (impl AsyncRead + Unpin),
) -> Result<WireMessage, String> {
    let bytes = read_packet(reader, MAX_PRE_AUTH_PAYLOAD_BYTES).await?;
    decode_pre_auth_wire_message(&bytes)
        .map(|(m, _)| m)
        .map_err(|_| "Invalid authentication message".to_owned())
}

enum SessionPacket {
    Frame(Packet),
    Skip,
    OversizedInput,
}

async fn discard_body(
    reader: &mut (impl AsyncRead + Unpin),
    mut size: usize,
) -> Result<(), String> {
    let mut scratch = Zeroizing::new(vec![0u8; size.min(16 * 1024)]);
    while size > 0 {
        let n = size.min(scratch.len());
        reader
            .read_exact(&mut scratch[..n])
            .await
            .map_err(|_| TRUNCATED_FRAME.to_owned())?;
        size -= n;
    }
    Ok(())
}

async fn read_session_packet(
    reader: &mut (impl AsyncRead + Unpin),
    limit: usize,
) -> Result<SessionPacket, String> {
    let raw = read_raw_header(reader).await?;
    let header = match parse_header(raw) {
        Ok(header) => header,
        // The codec enforces 2 KiB before decoding the event. Only discard bounded
        // post-auth input, under the same timeout as a normal control frame.
        Err(ProtocolError::PayloadTooLarge { len, .. })
            if raw[6] == FrameKind::Input as u8 && len <= limit =>
        {
            discard_body(reader, len).await?;
            return Ok(SessionPacket::OversizedInput);
        }
        Err(_) => return Err("Invalid frame".into()),
    };
    let size = header.payload_len as usize;
    if header.kind == FrameKind::Clipboard
        && (size == 0 || size + FRAME_HEADER_LEN > MAX_CLIPBOARD_TEXT_WIRE_BYTES)
    {
        discard_body(reader, size).await?;
        return Ok(SessionPacket::Skip);
    }
    read_body(reader, raw, size, limit, memory::allocation_failed)
        .await
        .map(SessionPacket::Frame)
}

fn decode_session_message(bytes: &[u8]) -> Result<Option<WireMessage>, String> {
    match decode_wire_message(bytes) {
        Ok((message, _)) => Ok(Some(message)),
        Err(ProtocolError::Serialization(_)) if bytes[6] == FrameKind::Clipboard as u8 => Ok(None),
        Err(_) => Err("Invalid message".into()),
    }
}

pub(super) async fn write_wire_message(
    writer: &mut (impl AsyncWrite + Unpin),
    mut msg: WireMessage,
) -> Result<(), String> {
    let encoded = encode_wire_message(&msg);
    if let WireMessage::AuthRequest {
        otp_code: Some(code),
        ..
    } = &mut msg
    {
        code.zeroize();
    }
    if let WireMessage::AuthRequest {
        pin_or_token: Some(secret_val),
        ..
    }
    | WireMessage::AuthResponse {
        resume_token: Some(secret_val),
        ..
    }
    | WireMessage::HostFilePick {
        token: secret_val, ..
    }
    | WireMessage::FileOffer {
        token: secret_val, ..
    }
    | WireMessage::FileStreamAttach {
        token: secret_val, ..
    } = &mut msg
    {
        secret_val.zeroize();
    }
    let bytes = Packet::new(encoded.map_err(|_| "Cannot encode message".to_owned())?);
    write_raw_frame(writer, &bytes).await
}

pub(super) async fn write_raw_frame(
    writer: &mut (impl AsyncWrite + Unpin),
    bytes: &[u8],
) -> Result<(), String> {
    timeout(Duration::from_secs(5), async {
        writer.write_all(bytes).await?;
        writer.flush().await
    })
    .await
    .map_err(|_| SEND_TIMEOUT.to_owned())?
    .map_err(|_| SEND_FAILED.to_owned())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SessionSnapshot {
    pub(super) epoch: u64,
    pub(super) desktop: DesktopKind,
    pub(super) allow_uac: bool,
    pub(super) monitors: Vec<MonitorInfo>,
    pub(super) active_ids: Vec<u32>,
}

impl SessionSnapshot {
    fn pointer_position(&self, monitor_id: u32, norm_x: u16, norm_y: u16) -> Option<(i32, i32)> {
        self.monitors
            .iter()
            .find(|m| m.id == monitor_id)?
            .physical_point(norm_x, norm_y)
    }

    pub(super) fn initial(monitors: Vec<MonitorInfo>, allow_uac: bool) -> Self {
        let active_ids = monitors
            .iter()
            .find(|m| m.is_primary)
            .or_else(|| monitors.first())
            .map(|m| vec![m.id])
            .unwrap_or_default();
        Self {
            epoch: 0,
            desktop: DesktopKind::Default,
            allow_uac,
            monitors,
            active_ids,
        }
    }

    pub(crate) fn updated(
        &self,
        desktop: DesktopKind,
        allow_uac: bool,
        monitors: Vec<MonitorInfo>,
    ) -> Result<Self, String> {
        validate_monitors(&monitors)?;
        let mut active_ids = self.active_ids.clone();
        active_ids.retain(|id| monitors.iter().any(|m| m.id == *id));
        if active_ids.is_empty() {
            if let Some(m) = monitors
                .iter()
                .find(|m| m.is_primary)
                .or_else(|| monitors.first())
            {
                active_ids.push(m.id);
            }
        }
        Ok(Self {
            epoch: self
                .epoch
                .checked_add(1)
                .ok_or_else(|| "Display epoch exhausted".to_owned())?,
            desktop,
            allow_uac,
            monitors,
            active_ids,
        })
    }
}

#[derive(Default, Clone, PartialEq, Eq, Debug)]
pub(crate) struct VddPermissions {
    pub(crate) managed: Vec<u32>,
    pub(crate) add: bool,
    pub(crate) remove: bool,
    pub(crate) reason: Option<&'static str>,
}

/// `busy`: the driver does not answer for a moment. No viewer knows a word for that here, and
/// one that it does not know would cost it the whole layout, so it gets none.
pub(crate) fn vdd_unavailable_reason(
    driver: &str,
    allowed: bool,
    can_add: bool,
    busy: bool,
    slots: usize,
) -> Option<&'static str> {
    match driver {
        "notInstalled" => Some("notInstalled"),
        "restartRequired" => Some("restartRequired"),
        "ready" if !allowed => Some("policyDisabled"),
        "ready" if slots >= 4 || !can_add && !busy => Some("noFreeSlot"),
        "ready" => None,
        _ => Some("enumerationError"),
    }
}

pub(crate) fn compute_vdd_permissions(
    status: Option<&VirtualDisplayStatus>,
    monitors: &[MonitorInfo],
    allowed: bool,
    desktop: DesktopKind,
) -> VddPermissions {
    if desktop != DesktopKind::Default {
        return VddPermissions {
            reason: Some("policyDisabled"),
            ..Default::default()
        };
    }
    let Some(status) = status else {
        return VddPermissions {
            reason: Some("enumerationError"),
            ..Default::default()
        };
    };
    let reason = vdd_unavailable_reason(
        &status.driver_state,
        allowed,
        status.can_add,
        status.add_unavailable_reason.as_deref() == Some("busy"),
        status.managed_monitor_ids.len(),
    );
    if status.driver_state != "ready" {
        return VddPermissions {
            reason,
            ..Default::default()
        };
    }
    let managed: Vec<u32> = status
        .managed_monitor_ids
        .iter()
        .copied()
        .filter(|id| monitors.iter().any(|m| m.id == *id))
        .collect();
    VddPermissions {
        reason,
        add: status.can_add && reason.is_none(),
        remove: allowed
            && status.can_remove
            && monitors
                .iter()
                .any(|m| managed.contains(&m.id) && !m.is_primary),
        managed,
    }
}

#[derive(Default)]
pub(crate) struct DesktopStability(u8);

impl DesktopStability {
    /// Require two consecutive `Default` observations to recover after a held state.
    pub(crate) fn observe(
        &mut self,
        was_held: bool,
        current: DesktopKind,
        observed: DesktopKind,
        allow_uac: bool,
    ) -> DesktopKind {
        let now_controllable = is_desktop_controllable(observed, allow_uac);
        if !now_controllable || !was_held {
            self.0 = 0;
            return observed;
        }
        if observed == DesktopKind::Default || (observed == DesktopKind::Winlogon && allow_uac) {
            self.0 = self.0.saturating_add(1);
            if self.0 >= 2 {
                self.0 = 0;
                observed
            } else {
                current
            }
        } else {
            self.0 = 0;
            observed
        }
    }
}

/// Pure wire-message planner for desktop/display state changes (unit-tested directly).
pub(crate) struct TransitionPlan {
    pub(crate) next: SessionSnapshot,
    pub(crate) held: bool,
    pub(crate) messages: Vec<WireMessage>,
}

impl TransitionPlan {
    async fn prepare_input(
        &self,
        input: &InputActor,
        snapshot: &watch::Sender<Arc<SessionSnapshot>>,
    ) {
        if self.held {
            snapshot.send_replace(Arc::new(self.next.clone()));
        }
        // SetEpoch releases held keys and retires stale jobs in one actor turn.
        input.set_epoch(self.next.epoch).await;
    }
}

fn monitor_layout_message(snapshot: &SessionSnapshot, policy: &VddPermissions) -> WireMessage {
    WireMessage::MonitorLayoutChanged {
        epoch: snapshot.epoch,
        monitors: snapshot.monitors.clone(),
        active_ids: snapshot.active_ids.clone(),
        availability: if snapshot.active_ids.is_empty() {
            DisplayAvailability::WaitingDisplay
        } else {
            DisplayAvailability::Ready
        },
        managed_ids: policy.managed.clone(),
        can_add_virtual: policy.add,
        can_remove_virtual: policy.remove,
        vdd_unavailable_reason: policy.reason.map(str::to_owned),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn plan_desktop_transition(
    old: &SessionSnapshot,
    desktop: DesktopKind,
    allow_uac: bool,
    monitors: Vec<MonitorInfo>,
    vdd_status: Option<&VirtualDisplayStatus>,
    allow_remote_vdd: bool,
    view_only: bool,
    dynamic: bool,
    include_layout: bool,
) -> Result<TransitionPlan, String> {
    let controllable_desktop = is_desktop_controllable(desktop, allow_uac);
    let held = !controllable_desktop;
    let next = old.updated(desktop, allow_uac, monitors)?;
    let policy = compute_vdd_permissions(
        vdd_status,
        &next.monitors,
        allow_remote_vdd && !view_only,
        desktop,
    );
    let mut messages = Vec::with_capacity(3);
    // Running as LocalSystem means UIPI never blocks elevated windows.
    messages.push(WireMessage::DesktopStateChanged {
        epoch: next.epoch,
        desktop,
        controllable: !held && (!next.active_ids.is_empty() || desktop == DesktopKind::Winlogon),
        uipi_blocked: false,
    });
    if dynamic && !held && include_layout {
        messages.push(monitor_layout_message(&next, &policy));
    }
    if !held {
        messages.push(WireMessage::StateBarrier { epoch: next.epoch });
    }
    Ok(TransitionPlan {
        next,
        held,
        messages,
    })
}

struct SessionMutable {
    view_only: bool,
    active_desktop: DesktopKind,
    display_epoch: u64,
    desktop_held: bool,
    /// Held only until the viewer knows the new screen layout. Files go on.
    layout_pause: bool,
    // One-shot (permission epoch, window station sequence) for the first poll.
    clipboard_baseline: Option<(u64, u32)>,
    uac_control_active: bool,
    vdd_permissions: VddPermissions,
}

// Consent is single-use and belongs to this transport. Only the resulting
// device lease is shared with a recovery ticket, never a pending offer.
pub(super) enum RememberSlot {
    Immediate(store::RememberOffer),
    DeferredWinlogon(store::DeferredRememberOffer),
}

impl RememberSlot {
    pub(super) fn until(&self) -> Option<u64> {
        match self {
            Self::Immediate(offer) => Some(offer.until()),
            Self::DeferredWinlogon(_) => None,
        }
    }
}

pub(super) struct SessionShared {
    pub(super) session_id: String,
    pub(super) peer: VerifiedPeer,
    pub(super) extensions: Vec<String>,
    worker_state: Arc<WorkerState>,
    pub(super) scope_held: Arc<AtomicBool>,
    pub(super) unseen: super::video::Unseen,
    pub(super) privacy: Arc<super::display::PrivacyGate>,
    pub(super) curtain: Arc<super::display::CurtainControl>,
    pub(super) codec: Arc<super::codec::CodecControl>,
    pub(super) ended: AtomicBool,
    input_inject_failures: AtomicU64,
    inner: Mutex<SessionMutable>,
    pub(super) clipboard_ready: tokio::sync::Notify,
    pub(super) refusals: Arc<Refusals>,
    pub(super) temporary_vdd: super::TempVddList,
    devices: store::DeviceSession,
    remember_offer: Mutex<Option<RememberSlot>>,
    can_remember: bool,
    view_only_limit: bool,
    origin_auth_mode: Option<tailnet_desk_protocol::AuthMode>,
    otp_verified: bool,
}

impl SessionShared {
    pub(super) fn new(
        session_id: String,
        peer: VerifiedPeer,
        extensions: Vec<String>,
        view_only: bool,
        worker_state: Arc<WorkerState>,
        temporary_vdd: super::TempVddList,
    ) -> Self {
        let (privacy, curtain) = {
            let session = temporary_vdd.lock().unwrap_or_else(|p| p.into_inner());
            (
                session.display.privacy.clone(),
                session.display.curtain.clone(),
            )
        };
        let allow_uac = worker_state.session_allows_uac(
            &peer.tailnet_name,
            &peer.peer_id,
            None,
            false,
            view_only,
        );
        privacy.activate_session(DesktopKind::Default, allow_uac);
        let hevc_negotiated = extensions
            .iter()
            .any(|e| e == tailnet_desk_protocol::EXT_VIDEO_HEVC);
        // EXT_DESKTOP_STATE sessions must start held until the viewer ACKs the
        // initial epoch=1 StateBarrier; legacy peers without EXT_DESKTOP_STATE
        // remain unheld to preserve compat/v110-protocol.
        let desktop_held = extensions.iter().any(|e| e == EXT_DESKTOP_STATE);
        let codec = Arc::new(super::codec::CodecControl::new(
            hevc_negotiated,
            None,
            std::time::Instant::now(),
        ));
        Self {
            privacy,
            curtain,
            codec,
            ended: AtomicBool::new(false),
            input_inject_failures: AtomicU64::new(0),
            session_id,
            peer,
            extensions,
            worker_state,
            scope_held: Arc::default(),
            unseen: Default::default(),
            clipboard_ready: tokio::sync::Notify::new(),
            refusals: Arc::default(),
            inner: Mutex::new(SessionMutable {
                view_only,
                active_desktop: DesktopKind::Default,
                display_epoch: 0,
                desktop_held,
                layout_pause: false,
                clipboard_baseline: None,
                uac_control_active: false,
                vdd_permissions: VddPermissions::default(),
            }),
            temporary_vdd,
            devices: store::DeviceSession::default(),
            remember_offer: Mutex::new(None),
            can_remember: false,
            view_only_limit: false,
            origin_auth_mode: None,
            otp_verified: false,
        }
    }

    pub(super) fn with_auth_context(
        mut self,
        origin_auth_mode: tailnet_desk_protocol::AuthMode,
        otp_verified: bool,
    ) -> Self {
        self.origin_auth_mode = Some(origin_auth_mode);
        self.otp_verified = otp_verified;
        let allow_uac = self.allows_uac_control();
        self.privacy.set_allow_uac(allow_uac);
        self
    }

    pub(super) fn with_devices(
        mut self,
        devices: store::DeviceSession,
        offer: Option<RememberSlot>,
    ) -> Self {
        self.devices = devices;
        self.can_remember = offer.is_some();
        self.remember_offer = Mutex::new(offer);
        self
    }

    /// `view_only_limit` is what the host granted, not the view the session is in.
    pub(super) fn with_access_limits(mut self, one_time: bool, view_only_limit: bool) -> Self {
        self.view_only_limit = view_only_limit;
        if one_time {
            self.can_remember = false;
            self.remember_offer = Mutex::new(None);
        }
        self
    }

    fn record_input_inject_failure(&self, event_kind: &'static str, error: &str) -> u64 {
        let count = self.input_inject_failures.fetch_add(1, Ordering::Relaxed) + 1;
        if should_log_input_failure(count) {
            tracing::warn!(
                event_kind,
                failures = count,
                %error,
                "host input injection failed"
            );
        }
        count
    }

    #[cfg(test)]
    pub(super) fn input_inject_failures(&self) -> u64 {
        self.input_inject_failures.load(Ordering::Relaxed)
    }

    // A deferred grant must not rely on the tags from session startup.
    async fn refresh_for_grant(&self) -> Result<Option<VerifiedPeer>, String> {
        let mut current =
            refresh_tagged_peer(self.store(), &self.peer, TagRefresh::Grant, lookup_peer)
                .await
                .inspect_err(|_| {
                    // Even a denied grant races the periodic verification.
                    self.worker_state.record_peer_check(self, None, now_unix());
                })?;
        if let Some(peer) = &mut current {
            if !self
                .worker_state
                .record_peer_check(self, Some(peer), now_unix())
            {
                return Err("Connection declined".into());
            }
        }
        Ok(current)
    }

    async fn remember_device(
        &self,
        digest: [u8; 32],
        desktop: DesktopKind,
        held: bool,
        view_only: bool,
    ) -> Result<Option<u64>, String> {
        // An early request on Winlogon must consume the slot too.
        if !self.can_remember {
            return Ok(None);
        }
        let Some(slot) = self.remember_offer.lock().ok().and_then(|mut s| s.take()) else {
            return Ok(None);
        };
        if held || self.is_held() || desktop != DesktopKind::Default {
            return Ok(None);
        }
        let peer = match self.refresh_for_grant().await? {
            Some(current) => current,
            None => {
                // Even on an unrestricted host the original handshake may have
                // expired. Snapshot the last renewal, not a replacement transport.
                let inner = self
                    .worker_state
                    .inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let Some(active) = inner.active.as_ref().filter(|active| {
                    active.summary.state == "connected"
                        && Arc::ptr_eq(&active.scope_held, &self.scope_held)
                }) else {
                    return Ok(None);
                };
                let mut proof = active.peer.clone();
                proof.invalidate_tags();
                proof
            }
        };
        if self.is_held() || self.display_access() != (desktop, view_only) {
            return Ok(None);
        }
        Ok(match slot {
            RememberSlot::Immediate(offer) if offer.matches_view(view_only) => {
                offer.accept_for(&self.devices, &peer, digest, now_unix())
            }
            RememberSlot::Immediate(_) => None,
            RememberSlot::DeferredWinlogon(offer) => offer.accept_for(
                &self.devices,
                &peer,
                digest,
                view_only,
                now_unix(),
                query_active_input_desktop,
            ),
        })
    }

    pub(super) fn with_resumed_codec(
        mut self,
        state: Option<tailnet_desk_protocol::CodecSessionState>,
    ) -> Self {
        if let Some(codec_state) = state {
            let hevc_negotiated = self.has_ext(tailnet_desk_protocol::EXT_VIDEO_HEVC);
            self.codec = Arc::new(super::codec::CodecControl::new(
                hevc_negotiated,
                Some(codec_state),
                std::time::Instant::now(),
            ));
        }
        self
    }

    pub(super) fn breaker(&self) -> tailnet_desk_capture::CrashCircuitBreaker {
        self.worker_state.breaker()
    }

    pub(super) fn store(&self) -> &store::HostStore {
        &self.worker_state.store
    }

    pub(super) fn file_policy(&self) -> Option<tailnet_desk_protocol::PeerTagPolicy> {
        let (inbound, tags) = self
            .store()
            .file_stream_policy(&self.peer.tailnet_name, &self.peer.peer_id)?;
        super::permits_mode(inbound, self.origin_auth_mode?).then_some(tags)
    }

    // A resume can reuse the session ID, but never the transport's gate. Do
    // not run the CLI or read the protected store under the admission lock.
    pub(super) fn with_file_slot(
        &self,
        check: impl FnOnce(&mut super::ActiveSlot) -> bool,
    ) -> bool {
        let mut inner = self
            .worker_state
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        inner.active.as_mut().is_some_and(|active| {
            !self.ended.load(Ordering::Acquire)
                && Arc::ptr_eq(&active.scope_held, &self.scope_held)
                && Some(active.auth_mode) == self.origin_auth_mode
                && active.accepts_file(&self.session_id, &self.peer)
                && check(active)
        })
    }

    pub(super) fn live_file_policy(&self) -> Option<tailnet_desk_protocol::PeerTagPolicy> {
        self.worker_state
            .with_live_file_policy(&self.session_id, &self.peer, |active, tags, _| {
                (!self.ended.load(Ordering::Acquire)
                    && Arc::ptr_eq(&active.scope_held, &self.scope_held)
                    && Some(active.auth_mode) == self.origin_auth_mode)
                    .then_some(tags)
            })
    }

    pub(super) fn has_ext(&self, ext: &str) -> bool {
        self.extensions.iter().any(|e| e == ext)
    }

    pub(super) fn options(&self) -> ServiceHostOptions {
        self.worker_state.options()
    }

    pub(super) fn allows_uac_control(&self) -> bool {
        self.worker_state.session_allows_uac(
            &self.peer.tailnet_name,
            &self.peer.peer_id,
            self.origin_auth_mode,
            self.otp_verified,
            self.is_view_only(),
        )
    }

    pub(super) fn is_view_only(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .view_only
    }

    pub(super) fn display_access(&self) -> (DesktopKind, bool) {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        (inner.active_desktop, inner.view_only)
    }

    pub(super) fn view_only_capped(&self) -> bool {
        self.view_only_limit || self.devices.view_only()
    }

    async fn promote_control(
        &self,
        generation: u64,
        epoch: u64,
        refresh: impl Future<Output = Result<Option<VerifiedPeer>, String>>,
    ) -> Result<bool, String> {
        // A live PC rule is not a permanent limit on the credential. Refuse
        // before a failing CLI call could invalidate a legitimate view session.
        if self.view_only_capped()
            || !self
                .worker_state
                .control_allowed(&self.peer.tailnet_name, &self.peer.peer_id)
        {
            return Ok(false);
        }
        let tags = match refresh.await? {
            Some(_) => super::AdmissionTags::Verified,
            None => super::AdmissionTags::Skipped,
        };
        Ok(self.apply_view(false, tags, generation, epoch))
    }

    #[cfg(test)]
    pub(super) fn set_share_clipboard(&self, share: bool) {
        let mut opts = self.worker_state.options();
        opts.share_clipboard_to_viewer = share;
        self.worker_state.set_options(opts);
    }

    #[cfg(test)]
    pub(super) fn set_view_only(&self, view_only: bool) -> bool {
        self.apply_view(
            view_only,
            super::AdmissionTags::Verified,
            self.privacy.generation(),
            self.display_epoch(),
        )
    }

    fn apply_view(
        &self,
        view_only: bool,
        tags: super::AdmissionTags,
        generation: u64,
        epoch: u64,
    ) -> bool {
        if !view_only && self.view_only_capped() {
            return false;
        }
        if !self
            .worker_state
            .change_session_view(self, view_only, tags, || {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                // Verification can outlive a pause or a desktop switch. Only a
                // restriction may cross the boundary, never a grant of control.
                if !view_only
                    && (inner.desktop_held
                        || inner.display_epoch != epoch
                        || !self.privacy.permits(generation))
                {
                    return None;
                }
                if inner.view_only != view_only {
                    if view_only {
                        self.privacy.invalidate_vdd();
                    }
                    inner.clipboard_baseline = None;
                    self.privacy.invalidate_clipboard();
                }
                inner.view_only = view_only;
                if view_only {
                    inner.uac_control_active = false;
                    self.curtain.disable("viewOnly");
                }
                Some(self.build_summary_locked(&inner))
            })
        {
            return false;
        }
        let allow_uac = self.worker_state.session_allows_uac(
            &self.peer.tailnet_name,
            &self.peer.peer_id,
            self.origin_auth_mode,
            self.otp_verified,
            view_only,
        );
        self.privacy.set_allow_uac(allow_uac);
        if view_only {
            self.cancel_all_file_transfers();
        }
        self.worker_state
            .enforce_active_scope(super::ScopeCheck::Ready, false);
        true
    }

    pub(super) fn file_registry(&self) -> FileTransferRegistry {
        self.worker_state.files().clone()
    }

    pub(super) fn cancel_file_transfer(&self, transfer_id: &str) {
        self.worker_state
            .files()
            .cancel_transfer(&self.session_id, transfer_id);
    }

    pub(super) fn cancel_all_file_transfers(&self) {
        self.worker_state.files().cancel_session(&self.session_id);
    }

    pub(super) fn observe_file_desktop(&self, observed: DesktopKind) {
        if observed != DesktopKind::Default {
            self.worker_state.hide_pointer();
            self.curtain.disable("secureDesktop");
            // Retire queued clipboard jobs even if this peer has no desktopState.
            self.privacy.invalidate_clipboard();
            self.cancel_all_file_transfers();
        }
    }

    async fn pointer_ping(
        &self,
        snapshot: &SessionSnapshot,
        monitor_id: u32,
        norm_x: u16,
        norm_y: u16,
    ) {
        if !self.has_ext(super::EXT_GHOST_POINTER)
            || !self.options().allow_ghost_pointer
            || snapshot.desktop != DesktopKind::Default
            || self.is_held()
        {
            return;
        }
        let Some((x, y)) = snapshot.pointer_position(monitor_id, norm_x, norm_y) else {
            return;
        };
        let epoch = self.privacy.media_epoch();
        let worker = &self.worker_state;
        if worker.pointer.get().is_none() {
            let Ok(Ok(overlay)) =
                tokio::task::spawn_blocking(super::pointer_overlay::GhostPointerOverlay::start)
                    .await
            else {
                return;
            };
            let _ = worker.pointer.set(overlay);
        }
        // Initialization can span a privacy toggle, a layout switch, or an
        // option change. Serialize publication with worker-side revocation.
        let inner = worker.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.options.allow_ghost_pointer
            && inner
                .active
                .as_ref()
                .is_some_and(|a| Arc::ptr_eq(&a.scope_held, &self.scope_held))
            && !self.ended.load(Ordering::Acquire)
            && !self.scope_held()
            && self.privacy.allow_video_for_epoch(epoch)
            && crate::console_desktop() == DesktopKind::Default
        {
            if let Some(overlay) = worker.pointer.get() {
                overlay.show_ping(x, y, &self.peer.host_name);
            }
        }
    }

    pub(super) fn scope_held(&self) -> bool {
        self.scope_held.load(Ordering::Acquire)
    }

    pub(super) fn is_held(&self) -> bool {
        self.privacy.paused()
            || self.scope_held()
            || self
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .desktop_held
    }

    /// File transfers do not depend on the screens, so a new layout does not stop them.
    pub(super) fn files_held(&self) -> bool {
        self.privacy.paused() || self.scope_held() || {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.desktop_held && !inner.layout_pause
        }
    }

    pub(super) fn display_epoch(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .display_epoch
    }

    pub(super) fn ack_epoch(&self, epoch: u64, desktop: DesktopKind, allow_uac: bool) {
        self.ack_epoch_with(epoch, desktop, allow_uac, || {
            // Both threads use WinSta0. This query neither opens the clipboard
            // nor needs the runtime thread to switch desktops.
            if query_active_input_desktop().ok() == Some(DesktopKind::Default) {
                clipboard_sequence()
            } else {
                0
            }
        });
    }

    pub(super) fn ack_epoch_with(
        &self,
        epoch: u64,
        desktop: DesktopKind,
        allow_uac: bool,
        sequence: impl FnOnce() -> u32,
    ) {
        // Sample before options (worker lock), then validate under the session lock.
        let grant = self.clipboard_epoch();
        // A viewer can connect on the lock screen, or a newer layout can
        // supersede the first announcement before it is acknowledged.
        let initial_share = desktop == DesktopKind::Default
            && self.has_ext(EXT_DESKTOP_STATE)
            && self.shares_clipboard();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !self.scope_held()
            && inner.display_epoch == epoch
            && inner.active_desktop == desktop
            && is_desktop_controllable(desktop, allow_uac)
        {
            let resume = inner.desktop_held;
            let initial = resume
                && !inner.layout_pause
                && initial_share
                && !inner.view_only
                && !self.view_only_capped();
            inner.desktop_held = false;
            inner.layout_pause = false;
            if initial && self.clipboard_grant_current(grant) {
                let seq = sequence();
                if seq != 0 && self.clipboard_grant_current(grant) {
                    inner.clipboard_baseline = Some((grant, seq));
                }
            }
            if resume {
                self.clipboard_ready.notify_one();
            }
            inner.uac_control_active =
                !inner.view_only && desktop == DesktopKind::Winlogon && allow_uac;
            drop(inner);
            self.worker_state.refresh_session_summary(self);
        }
    }

    pub(super) fn apply_transition(
        &self,
        epoch: u64,
        desktop: DesktopKind,
        allow_uac: bool,
        held: bool,
        boundary: bool,
        policy: VddPermissions,
    ) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let initial = boundary && inner.display_epoch == 0;
        inner.display_epoch = epoch;
        let switched = inner.active_desktop != desktop;
        inner.active_desktop = desktop;
        if held || desktop != DesktopKind::Default {
            self.curtain.disable("secureDesktop");
        }
        let was_held = inner.desktop_held;
        if held || boundary {
            inner.desktop_held = true;
        }
        // Layout-only barriers pause I/O but do not change clipboard authority.
        let revoke = initial || switched || held || desktop != DesktopKind::Default;
        inner.layout_pause = !revoke && (inner.layout_pause || (boundary && !was_held));
        if revoke {
            inner.clipboard_baseline = None;
            self.privacy.invalidate_clipboard();
        }
        inner.uac_control_active =
            !held && !inner.view_only && desktop == DesktopKind::Winlogon && allow_uac;
        inner.vdd_permissions = policy;
        drop(inner);
        self.privacy.sync_desktop(desktop, allow_uac, true);
        if revoke {
            self.worker_state.hide_pointer();
            self.cancel_all_file_transfers();
        }
        self.worker_state.refresh_session_summary(self);
    }

    /// Updates VDD permissions when neither desktop, UAC policy, nor monitor
    /// geometry changed. Never sets `desktop_held = true` or bumps `MediaGate`.
    pub(super) fn update_vdd_permissions(&self, policy: VddPermissions) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.vdd_permissions = policy;
    }

    pub(super) fn apply_subscription(
        &self,
        epoch: u64,
        ids: Vec<u32>,
        snapshot: &watch::Sender<Arc<SessionSnapshot>>,
    ) {
        let cur = snapshot.borrow().clone();
        if cur.epoch != epoch || !is_desktop_controllable(cur.desktop, cur.allow_uac) {
            return;
        }
        // Capture has already switched. A pause must not hide that from the session, or the
        // pointer would be ignored on the new monitor after sharing resumes. Input itself
        // stays blocked by the pause.
        if self.scope_held()
            || self
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .desktop_held
        {
            return;
        }
        snapshot.send_modify(|v| Arc::make_mut(v).active_ids = ids);
    }

    pub(super) fn clipboard_epoch(&self) -> u64 {
        self.privacy.clipboard_epoch.load(Ordering::Acquire)
    }

    pub(super) fn clipboard_watch_epoch(&self) -> Option<u64> {
        let (epoch, paused, _) = self.clipboard_watch_state();
        epoch.filter(|_| !paused)
    }

    fn clipboard_grant_current(&self, epoch: u64) -> bool {
        !self.ended.load(Ordering::Acquire)
            && !self.scope_held()
            && !self.privacy.paused()
            && self.clipboard_epoch() == epoch
    }

    pub(super) fn take_clipboard_baseline(&self, epoch: u64) -> Option<u32> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        // A new Default desktop may have been acknowledged while the poll was binding.
        let (_, seq) = inner
            .clipboard_baseline
            .take_if(|(grant, _)| *grant == epoch)?;
        self.clipboard_grant_current(epoch).then_some(seq)
    }

    // Sample eligibility and the temporary ACK pause under the same lock.
    pub(super) fn clipboard_watch_state(&self) -> (Option<u64>, bool, u64) {
        let epoch = self.clipboard_epoch();
        let enabled = self.shares_clipboard();
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let eligible = enabled
            && !inner.view_only
            && !self.view_only_capped()
            && !self.privacy.paused()
            && inner.active_desktop == DesktopKind::Default
            && self.clipboard_epoch() == epoch;
        (
            eligible.then_some(epoch),
            inner.desktop_held || self.scope_held(),
            inner.display_epoch,
        )
    }

    fn shares_clipboard(&self) -> bool {
        !self.is_view_only()
            && !self.view_only_capped()
            && self.options().share_clipboard_to_viewer
            && self.has_ext(EXT_CLIPBOARD_SYNC)
    }

    pub(super) fn allows_clipboard_send(&self, expected_epoch: u64) -> bool {
        self.clipboard_watch_epoch() == Some(expected_epoch)
    }

    pub(super) fn allows_clipboard_receive(&self, expected_epoch: u64) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        !inner.view_only
            && !self.view_only_capped()
            && !self.scope_held()
            && !inner.desktop_held
            && inner.active_desktop == DesktopKind::Default
            && !self.privacy.paused()
            && self.clipboard_epoch() == expected_epoch
    }

    fn vdd_denial(&self) -> &'static str {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .vdd_permissions
            .reason
            .unwrap_or("displayUnavailable")
    }

    pub(super) fn can_perform_vdd(
        &self,
        expected_epoch: Option<u64>,
        add: bool,
        target_id: Option<u32>,
    ) -> bool {
        let opts = self.options();
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if self.privacy.paused() || self.scope_held() || !self.has_ext(EXT_VIRTUAL_DISPLAY) {
            return false;
        }
        // Headless recovery is a local host policy, independent of viewer ACKs.
        let Some(ep) = expected_epoch else {
            return add
                && opts.auto_create_vdd_on_headless
                && is_desktop_controllable(inner.active_desktop, inner.uac_control_active);
        };
        if inner.desktop_held
            || inner.active_desktop != DesktopKind::Default
            || inner.view_only
            || !opts.allow_remote_vdd_control
            || ep != inner.display_epoch
        {
            return false;
        }
        if add {
            inner.vdd_permissions.add
        } else {
            inner.vdd_permissions.remove
                && target_id.is_some_and(|mid| inner.vdd_permissions.managed.contains(&mid))
        }
    }

    pub(super) fn summary(&self) -> ServiceHostSession {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.build_summary_locked(&inner)
    }

    fn build_summary_locked(&self, inner: &SessionMutable) -> ServiceHostSession {
        ServiceHostSession {
            session_id: self.session_id.clone(),
            peer_id: self.peer.peer_id.clone(),
            peer_name: self.peer.host_name.clone(),
            peer_ip: self.peer.tailscale_ip.to_string(),
            state: "connected".into(),
            view_only: inner.view_only,
            active_desktop: inner.active_desktop,
            uac_control_active: inner.uac_control_active,
            privacy_paused: self.privacy.paused(),
            pause: None,
            host_curtain_active: self.curtain.is_active(),
            origin_auth_mode: self.origin_auth_mode,
            otp_verified: self.otp_verified,
        }
    }
}

/// Dedicated OS thread owning `Win32InputInjector` so `SetThreadDesktop` never
/// collides with Tokio threads or clipboard message windows.
enum InputJob {
    Inject {
        event: InputEvent,
        snapshot: Arc<SessionSnapshot>,
        bounds: VirtualDesktopBounds,
        reply: oneshot::Sender<Result<(), String>>,
    },
    ReleaseAll {
        reply: oneshot::Sender<Result<usize, String>>,
    },
    /// One release that was held back or refused.
    LetGo {
        event: InputEvent,
        reply: oneshot::Sender<()>,
    },
    SetEpoch {
        epoch: u64,
        reply: oneshot::Sender<bool>,
    },
    /// A move is on its way, and it may not get here. It counts as refused until it has
    /// arrived.
    MoveRefused,
    /// Made by the input thread itself while key-ups wait to be accepted.
    RetryReleases,
}

/// Buttons and the wheel act where the pointer is. After a move that failed, that is not
/// where the viewer pointed, so they are dropped until a move arrives.
#[derive(Default)]
struct PointerPlace {
    wrong: bool,
    down: Vec<MouseButtonKind>,
    /// Presses that were dropped. Alone, a release could still open a menu.
    dropped: Vec<MouseButtonKind>,
}

impl PointerPlace {
    fn admits(&mut self, event: &InputEvent) -> bool {
        match event {
            InputEvent::MouseWheel { .. } => !self.wrong,
            InputEvent::MouseButton {
                button,
                pressed: true,
                ..
            } => {
                self.dropped.retain(|b| b != button);
                // The release of a button that is down has to arrive in any case.
                if self.wrong && !self.down.contains(button) {
                    self.dropped.push(*button);
                }
                !self.wrong
            }
            InputEvent::MouseButton {
                button,
                pressed: false,
                ..
            } => {
                self.down.retain(|b| b != button);
                let known = self.dropped.len();
                self.dropped.retain(|b| b != button);
                self.dropped.len() == known
            }
            _ => true,
        }
    }

    fn tried(&mut self, event: &InputEvent, arrived: bool) {
        match event {
            InputEvent::MouseMove { .. } => self.wrong = !arrived,
            InputEvent::MouseButton {
                button,
                pressed: true,
                ..
            } if !self.down.contains(button) => {
                let list = if arrived {
                    &mut self.down
                } else {
                    &mut self.dropped
                };
                list.push(*button);
            }
            _ => {}
        }
    }

    /// Everything was released.
    fn released(&mut self) {
        self.down.clear();
    }
}

/// If one of these gets lost, a key or button stays down.
fn lets_go(event: &InputEvent) -> bool {
    matches!(
        event,
        InputEvent::Key { pressed: false, .. }
            | InputEvent::UnicodeChar { pressed: false, .. }
            | InputEvent::MouseButton { pressed: false, .. }
            | InputEvent::ReleaseAllKeys
    )
}

/// Windows may have left the desktop that the viewer saw before the session noticed it. A click
/// on a UAC prompt must not land on the window behind it. Releases always go on: the injector
/// itself knows where a key was pressed, and a lost release would leave it down.
fn meant_for_another_desktop(
    event: &InputEvent,
    seen: DesktopKind,
    live: impl FnOnce() -> DesktopKind,
) -> bool {
    !lets_go(event) && live() != seen
}

/// Where the input of the viewer goes, and whether anybody sees what it does there.
#[derive(Default)]
struct Aim {
    at: Pointed,
    unseen: bool,
    woken: Option<Instant>,
}

impl Aim {
    /// Lets go of everything as soon as the picture there stands still. The buttons and the
    /// wheel then also need a move that arrives first.
    async fn look(&mut self, shared: &SessionShared, input: &InputActor, active_ids: &[u32]) {
        let before = self.unseen;
        self.unseen = (self.at).hidden(|on| shared.unseen.hides(on, active_ids));
        if self.unseen && !before {
            let _ = input.release_all().await;
            input.move_refused().await;
        }
    }

    /// A monitor that is asleep would never come back without any input.
    fn wake(&mut self, allow_uac: bool) {
        const AGAIN: Duration = Duration::from_secs(5);
        if self.woken.is_none_or(|at| at.elapsed() >= AGAIN) {
            self.woken = Some(Instant::now());
            if !cfg!(test) {
                tokio::spawn(wake_display(allow_uac));
            }
        }
    }
}

const RELEASE_RETRY: Duration = Duration::from_millis(100);

/// Waits for the next job. While `unreleased` key-ups are left, they are tried again every
/// `RELEASE_RETRY`: the viewer may send nothing more, or only what does not release them, and
/// the key would stay down. `retry_at` is kept between the calls.
fn next_input_job(
    rx: &mut mpsc::Receiver<InputJob>,
    unreleased: bool,
    retry_at: &mut Option<std::time::Instant>,
) -> Option<InputJob> {
    struct Unpark(thread::Thread);
    impl std::task::Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    if !unreleased {
        *retry_at = None;
        return rx.blocking_recv();
    }
    let waker = Arc::new(Unpark(thread::current())).into();
    let mut context = std::task::Context::from_waker(&waker);
    let deadline = *retry_at.get_or_insert_with(|| std::time::Instant::now() + RELEASE_RETRY);
    loop {
        // Before the next job, or many of them would put it off for ever.
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            *retry_at = None;
            return Some(InputJob::RetryReleases);
        }
        if let std::task::Poll::Ready(job) = rx.poll_recv(&mut context) {
            return job;
        }
        thread::park_timeout(left);
    }
}

// Outlives its session: a disconnect on a UAC prompt or the lock screen can only
// release that session's keys once the Default desktop is back.
static STRANDED: Mutex<StrandedReleases> = Mutex::new(StrandedReleases::new());
const STRANDED_RETRY: Duration = Duration::from_millis(500);
const STRANDED_LINGER: Duration = Duration::from_secs(600);

/// Key-ups that failed before their desktop went away. Each queue keeps its own
/// epoch and is replayed only on the Default desktop.
struct StrandedReleases {
    queues: Vec<PendingReleaseQueue>,
    drainer_active: bool,
    deadline: Option<Instant>,
}

impl StrandedReleases {
    const fn new() -> Self {
        Self {
            queues: Vec::new(),
            drainer_active: false,
            deadline: None,
        }
    }

    fn is_pending(&self) -> bool {
        !self.queues.is_empty()
    }

    fn keep(&mut self, queue: PendingReleaseQueue) {
        if !queue.is_empty() {
            self.queues.push(queue);
            self.deadline = Some(Instant::now() + STRANDED_LINGER);
        }
    }

    fn claim_on_exit(&mut self, queues: [PendingReleaseQueue; 2]) -> bool {
        for queue in queues {
            self.keep(queue);
        }
        if self.queues.is_empty() {
            return false;
        }
        // A queue kept at SetEpoch may have outlived its deadline before disconnect.
        self.deadline = Some(Instant::now() + STRANDED_LINGER);
        !std::mem::replace(&mut self.drainer_active, true)
    }

    // The final queue check and handoff share the lock with claim_on_exit.
    fn continue_draining(&mut self, now: Instant) -> bool {
        self.drainer_active = !self.queues.is_empty() && self.deadline.is_some_and(|d| now < d);
        self.drainer_active
    }

    /// Returns false only when a key may still be held on a usable desktop.
    fn retry(
        &mut self,
        on_default: impl FnOnce() -> bool,
        mut release: impl FnMut(&PendingReleaseQueue),
    ) -> bool {
        if self.queues.is_empty() || !on_default() {
            return true;
        }
        self.queues.retain(|queue| {
            release(queue);
            !queue.is_empty()
        });
        self.queues.is_empty()
    }
}

struct DrainerGuard<'a>(&'a Mutex<StrandedReleases>);

impl Drop for DrainerGuard<'_> {
    fn drop(&mut self) {
        // On normal exit continue_draining already handed off under the lock.
        if thread::panicking() {
            let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
            state.drainer_active = false;
        }
    }
}

fn stranded() -> std::sync::MutexGuard<'static, StrandedReleases> {
    STRANDED.lock().unwrap_or_else(|e| e.into_inner())
}

fn retry_stranded() -> bool {
    stranded().retry(
        || tailnet_desk_input::attach_thread_to_default_desktop().is_ok(),
        |queue| {
            let _ = queue.retry_on_default_desktop();
        },
    )
}

/// Moves `queue` to `epoch`. Returns true when unsent key-ups were set aside, in
/// which case `queue` is a new one and its injector must be rebuilt.
fn advance_release_queue(
    queue: &mut PendingReleaseQueue,
    epoch: u64,
    kept: &mut StrandedReleases,
) -> bool {
    if queue.is_empty() {
        queue.set_desktop_epoch(epoch);
        return false;
    }
    let next = PendingReleaseQueue::new();
    next.set_desktop_epoch(epoch);
    kept.keep(std::mem::replace(queue, next));
    true
}

/// Releases a session's keys without keeping its input thread alive.
pub(super) struct InputReleaser(mpsc::WeakSender<InputJob>);

impl InputReleaser {
    /// Waits briefly. Polls because callers may be on an async runtime thread.
    pub(super) fn release_within(self, limit: Duration) {
        let (reply, mut rx) = oneshot::channel();
        let sent = self
            .0
            .upgrade()
            .is_some_and(|tx| tx.try_send(InputJob::ReleaseAll { reply }).is_ok());
        let deadline = std::time::Instant::now() + limit;
        while sent
            && matches!(rx.try_recv(), Err(oneshot::error::TryRecvError::Empty))
            && std::time::Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(5));
        }
    }
}

#[derive(Clone)]
pub(super) struct InputActor {
    tx: mpsc::Sender<InputJob>,
    allow_uac: Arc<AtomicBool>,
    /// Kept by the input thread, which alone knows of every press and release.
    paste_keys: PasteKeys,
}

impl InputActor {
    fn spawn(
        allow_uac: bool,
        scope_held: Arc<AtomicBool>,
        privacy: Arc<super::display::PrivacyGate>,
    ) -> Result<Self, String> {
        let paste_keys = PasteKeys::default();
        let keys = paste_keys.clone();
        let spawned = Self::spawn_with(allow_uac, |mut rx, live_policy| {
            let builder = thread::Builder::new().name("svc-host-input".into());
            builder.spawn(move || {
                let mut queue = PendingReleaseQueue::new();
                queue.set_desktop_epoch(0);
                let mut injector =
                    Win32InputInjector::with_secure_desktop(queue.clone(), allow_uac);
                // A queued chord and its partial-insertion cleanup must never inherit UAC policy.
                let mut action_queue = PendingReleaseQueue::new();
                let mut actions = Win32InputInjector::with_release_queue(action_queue.clone());
                let mut current_allow = allow_uac;
                let mut current_epoch = 0;
                let mut generation = privacy.generation();
                let mut pointer = PointerPlace::default();
                let mut retry_at = None;
                while let Some(job) = next_input_job(
                    &mut rx,
                    !queue.is_empty() || !action_queue.is_empty() || stranded().is_pending(),
                    &mut retry_at,
                ) {
                    // A policy revocation cannot be queued behind pending input.
                    let next = live_policy.load(Ordering::Acquire);
                    if next != current_allow {
                        // Switch first: a key that is still held must not be released on
                        // a desktop that is no longer allowed.
                        injector.set_secure_desktop(next);
                        let _ = injector.release_all_stuck_keys();
                        pointer.released();
                        keys.released();
                        current_allow = next;
                    }
                    match job {
                        InputJob::Inject {
                            event,
                            snapshot,
                            bounds,
                            reply,
                        } => {
                            let admitted = pointer.admits(&event);
                            let res = if !admitted {
                                Ok(())
                            } else if !privacy.permits(generation)
                                || scope_held.load(Ordering::Acquire)
                                || snapshot.epoch != current_epoch
                                || meant_for_another_desktop(
                                    &event,
                                    snapshot.desktop,
                                    crate::console_desktop,
                                )
                            {
                                Err("Input layout changed".into())
                            } else if !retry_stranded() {
                                // A late key-up must never cancel a fresh press.
                                Err("Previous input cleanup pending".into())
                            } else if matches!(event, InputEvent::KeyChord { .. }) {
                                // Recheck on the OS thread after any wait in the input queue.
                                if !queue.is_empty()
                                    || tailnet_desk_input::attach_thread_to_default_desktop()
                                        .is_err()
                                {
                                    Err("Quick action unavailable".into())
                                } else {
                                    actions
                                        .inject(&event, &snapshot.monitors, &bounds)
                                        .map_err(|e| e.to_string())
                                }
                            } else if !action_queue.is_empty() && actions.retry_pending().is_err() {
                                Err("Quick action cleanup pending".into())
                            } else {
                                injector
                                    .inject(&event, &snapshot.monitors, &bounds)
                                    .map_err(|e| e.to_string())
                            };
                            if admitted {
                                pointer.tried(&event, res.is_ok());
                            }
                            keys.tried(&event, res.is_ok());
                            let _ = reply.send(res);
                        }
                        InputJob::ReleaseAll { reply } => {
                            generation = privacy.generation();
                            pointer.released();
                            keys.released();
                            let _ = retry_stranded();
                            let cleanup = actions.release_all_stuck_keys();
                            let res = injector
                                .release_all_stuck_keys()
                                .and_then(|count| cleanup.map(|released| count + released))
                                .map_err(|e| e.to_string());
                            let _ = reply.send(res);
                        }
                        InputJob::LetGo { event, reply } => {
                            // Not if its press was dropped.
                            if pointer.admits(&event) {
                                keys.tried(&event, true);
                                let _ = injector.let_go(&event);
                            }
                            let _ = reply.send(());
                        }
                        InputJob::SetEpoch { epoch, reply } => {
                            pointer.released();
                            keys.released();
                            let _ = actions.release_all_stuck_keys();
                            let _ = injector.release_all_stuck_keys();
                            let released = queue.is_empty() && action_queue.is_empty();
                            if epoch != current_epoch {
                                let mut kept = stranded();
                                if advance_release_queue(&mut action_queue, epoch, &mut kept) {
                                    actions = Win32InputInjector::with_release_queue(
                                        action_queue.clone(),
                                    );
                                }
                                if advance_release_queue(&mut queue, epoch, &mut kept) {
                                    injector = Win32InputInjector::with_secure_desktop(
                                        queue.clone(),
                                        current_allow,
                                    );
                                }
                                current_epoch = epoch;
                            }
                            let _ = reply.send(retry_stranded() && released);
                        }
                        InputJob::MoveRefused => pointer.wrong = true,
                        InputJob::RetryReleases => {
                            let _ = retry_stranded();
                            let _ = actions.retry_pending();
                            let _ = injector.retry_pending();
                        }
                    }
                }
                if !live_policy.load(Ordering::Acquire) {
                    injector.set_secure_desktop(false);
                }
                let _ = actions.release_all_stuck_keys();
                let _ = injector.release_all_stuck_keys();
                // Drop retries pending releases, so finish both injectors before detaching.
                drop(actions);
                drop(injector);
                let drain = stranded().claim_on_exit([action_queue, queue]);
                if drain {
                    let _guard = DrainerGuard(&STRANDED);
                    loop {
                        let _ = retry_stranded();
                        if !stranded().continue_draining(Instant::now()) {
                            break;
                        }
                        thread::sleep(STRANDED_RETRY);
                    }
                }
                let _ = tailnet_desk_input::release_thread_desktop();
            })
        })?;
        Ok(Self {
            paste_keys,
            ..spawned
        })
    }

    fn spawn_with(
        allow_uac: bool,
        spawn: impl FnOnce(
            mpsc::Receiver<InputJob>,
            Arc<AtomicBool>,
        ) -> std::io::Result<thread::JoinHandle<()>>,
    ) -> Result<Self, String> {
        let (tx, rx) = mpsc::channel(64);
        let policy = Arc::new(AtomicBool::new(allow_uac));
        spawn(rx, policy.clone()).map_err(|_| "Input thread unavailable".to_owned())?;
        Ok(Self {
            tx,
            allow_uac: policy,
            paste_keys: PasteKeys::default(),
        })
    }

    async fn inject(
        &self,
        event: InputEvent,
        snapshot: &Arc<SessionSnapshot>,
        bounds: VirtualDesktopBounds,
    ) -> Result<(), String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(InputJob::Inject {
                event,
                snapshot: snapshot.clone(),
                bounds,
                reply,
            })
            .await
            .map_err(|_| "Input ended".to_owned())?;
        rx.await.unwrap_or_else(|_| Err("Input ended".into()))
    }

    async fn move_refused(&self) {
        let _ = self.tx.send(InputJob::MoveRefused).await;
    }

    async fn release_all(&self) -> Result<usize, String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(InputJob::ReleaseAll { reply })
            .await
            .map_err(|_| "Input ended".to_owned())?;
        rx.await.unwrap_or_else(|_| Err("Input ended".into()))
    }

    /// For a release that cannot be injected now. The viewer does not send the other keys
    /// that it holds again, so they stay down.
    async fn let_go(&self, event: InputEvent) {
        let (reply, rx) = oneshot::channel();
        if self.tx.send(InputJob::LetGo { event, reply }).await.is_ok() {
            let _ = rx.await;
        }
    }

    async fn set_epoch(&self, epoch: u64) -> bool {
        let (reply, rx) = oneshot::channel();
        if self
            .tx
            .send(InputJob::SetEpoch { epoch, reply })
            .await
            .is_err()
        {
            return false;
        }
        rx.await.unwrap_or(false)
    }

    fn update_policy(&self, allow_uac: bool) {
        self.allow_uac.store(allow_uac, Ordering::Release);
    }

    fn releaser(&self) -> InputReleaser {
        InputReleaser(self.tx.downgrade())
    }
}

enum VddOp {
    Add {
        width: u32,
        height: u32,
        refresh_hz: u32,
    },
    Remove {
        monitor_id: u32,
    },
}

struct VddRequest {
    generation: u64,
    request_id: String,
    expected_epoch: u64,
    op: VddOp,
}

#[derive(Clone, Copy)]
struct HeadlessAuto(u8);

impl HeadlessAuto {
    fn new(headless: bool) -> Self {
        Self(if headless { 4 } else { 0 })
    }

    fn observe(&mut self, driver: &str, outputs: u32) -> bool {
        if self.0 == 0 {
            return false;
        }
        if outputs != 0 || !matches!(driver, "ready" | "notInstalled" | "enumerationError") {
            self.0 = 0;
            return false;
        }
        self.0 -= 1;
        driver == "ready"
    }

    fn complete(&mut self, result: &Result<Option<u32>, String>) {
        // A cancelled preview consumed this attempt, but did not supply a screen.
        // The next probe still has to confirm a headless, authorized desktop.
        if !matches!(
            result.as_ref().map_err(String::as_str),
            Ok(None)
                | Err("notInstalled"
                    | "enumerationError"
                    | "busy"
                    | "timeout"
                    | "displayUnavailable")
        ) {
            self.0 = 0;
        }
    }
}

impl SessionShared {
    /// Called with the capture mutation lock held. Never take a session lock here.
    pub(super) fn vdd_add_cancelled(&self, grant: u64) -> bool {
        self.ended.load(Ordering::Acquire)
            || self.scope_held()
            || self.privacy.paused()
            || self.privacy.vdd_epoch() != grant
    }

    /// Reserve under the same lock that retires this transport. Only the driver
    /// thread owns the reservation: dropping its async receiver cannot release it.
    pub(super) fn add_vdd_with(
        &self,
        add: impl FnOnce(bool) -> Result<Option<u32>, String>,
    ) -> Result<Option<u32>, String> {
        let worker = &self.worker_state;
        let pending = {
            let inner = worker.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.stopping
                || self.ended.load(Ordering::Acquire)
                || self.scope_held()
                || self.privacy.paused()
                || !inner.active.as_ref().is_some_and(|active| {
                    active.summary.state == "connected"
                        && Arc::ptr_eq(&active.scope_held, &self.scope_held)
                        && Arc::ptr_eq(&active.temporary_vdd, &self.temporary_vdd)
                })
            {
                return Err("displayUnavailable".into());
            }
            inner
                .options
                .cleanup_temp_vdd_on_disconnect
                .then(|| worker.display_adds.reserve())
        };
        let added = add(pending.is_some())?;
        if let Some(reservation) = pending {
            if let Some(id) = added {
                // The same list survives a ticketed resume. After a terminal close
                // hand the exact returned ID to its successor or to the cleanup queue.
                let accepted = self
                    .temporary_vdd
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .register(id);
                if !accepted {
                    worker.clean_displays(vec![id]);
                }
            }
            // Only a verified cancellation can finish without handing off an ID.
            // Errors and unwinding drop the reservation without this confirmation.
            reservation.confirm();
        }
        Ok(added)
    }
}

fn vdd_error_code(message: &str) -> String {
    let lower = message.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|word| lower.contains(word));
    let code = if has(&["not installed", "notinstalled"]) {
        "notInstalled"
    } else if has(&["restart", "reboot"]) {
        "restartRequired"
    } else if has(&["driver pipe"]) {
        // It answers again once it has finished what it does.
        "busy"
    } else if has(&[
        "four-display",
        "limit reached",
        "no free",
        "nofreeslot",
        "no available inactive",
        "no inactive",
        "no unused",
    ]) {
        "noFreeSlot"
    } else if has(&[
        "primary",
        "only display",
        "only monitor",
        "only active display",
    ]) {
        "primaryMonitor"
    } else if has(&["busy", "in progress"]) {
        "busy"
    } else if has(&["timeout", "timed out"]) {
        "timeout"
    } else if has(&["policy", "disabled"]) {
        "policyDisabled"
    } else if has(&["enumerat", "configuration query", "configuration size"]) {
        "enumerationError"
    } else {
        "displayUnavailable"
    };
    code.into()
}

// The capture backend binds the calling thread to the input desktop when
// applying a topology. Isolate that operation from the Tokio blocking pool.
async fn on_vdd_thread<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    let (tx, rx) = oneshot::channel();
    thread::Builder::new()
        .name("svc-vdd-control".into())
        .spawn(move || {
            let _ = tx.send(work());
        })
        .map_err(|_| "VDD thread unavailable".to_owned())?;
    rx.await.map_err(|_| "VDD task stopped".to_owned())
}

async fn run_vdd_manager(
    shared: Arc<SessionShared>,
    initial_headless: bool,
    skip_initial_tick: bool,
    refresh: super::video::CaptureRefresh,
    mut requests: mpsc::Receiver<VddRequest>,
    inventory: watch::Sender<Option<VirtualDisplayStatus>>,
    responses: mpsc::Sender<WireMessage>,
) -> Result<(), String> {
    let mut auto = HeadlessAuto::new(initial_headless);
    let mut tick = tokio::time::interval(Duration::from_secs(3));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    if skip_initial_tick {
        tick.reset();
    }
    loop {
        let req = tokio::select! {
            _ = tick.tick() => None,
            item = requests.recv() => Some(item.ok_or_else(|| "Session ended".to_owned())?),
        };
        if req.is_none()
            && !is_desktop_controllable(
                query_active_input_desktop().unwrap_or(DesktopKind::Unknown),
                shared.allows_uac_control(),
            )
        {
            continue;
        }
        let shared_c = shared.clone();
        let refresh = refresh.clone();
        let req_id = req.as_ref().map(|r| r.request_id.clone());
        let (result, status, next_auto) = on_vdd_thread(move || {
            let probed = probe_display_inventory();
            let grant = shared_c.privacy.vdd_epoch();
            let manual = req.is_some();
            let worker = &shared_c.worker_state;
            let add = |width, height, refresh_hz, allow_winlogon| {
                shared_c.add_vdd_with(|cleanup| {
                    let origin = if manual && cleanup && probed.display_count > 0 {
                        Some(
                            super::growth::Origin::capture(worker, &shared_c.scope_held)
                                .ok_or("displayUnavailable")?,
                        )
                    } else {
                        None
                    };
                    super::growth::observe(worker, origin, |events| {
                        vdd_control::add_session_monitor(
                            width,
                            height,
                            refresh_hz,
                            allow_winlogon,
                            cleanup,
                            &|| shared_c.vdd_add_cancelled(grant),
                            events,
                        )
                        .map(|monitor| monitor.map(|m| m.id))
                        .map_err(|e| vdd_error_code(&e.to_string()))
                    })
                })
            };
            if probed.display_count != 0 {
                auto = HeadlessAuto::new(false);
            }
            let Some(r) = req else {
                let desktop = query_active_input_desktop().unwrap_or(DesktopKind::Unknown);
                if !is_desktop_controllable(desktop, shared_c.allows_uac_control())
                    || !shared_c.can_perform_vdd(None, true, None)
                    || !auto.observe(&probed.driver_state, probed.display_count)
                {
                    return (Ok(None), Some(probed), auto);
                }
                let added = add(1920, 1080, 60, desktop == DesktopKind::Winlogon);
                auto.complete(&added);
                if let Ok(Some(_)) = added {
                    refresh.request();
                }
                return (added, Some(probe_display_inventory()), auto);
            };
            let allowed = shared_c.privacy.permits(r.generation)
                && match r.op {
                    VddOp::Add { .. } => {
                        shared_c.can_perform_vdd(Some(r.expected_epoch), true, None)
                    }
                    VddOp::Remove { monitor_id } => {
                        shared_c.can_perform_vdd(Some(r.expected_epoch), false, Some(monitor_id))
                    }
                };
            // A new explicit layout request supersedes any old, unclaimed handoff.
            if !allowed
                || crate::console_desktop() != DesktopKind::Default
                || super::growth::supersede(worker).is_err()
            {
                return (Err("displayUnavailable".into()), Some(probed), auto);
            }
            let applied = match r.op {
                VddOp::Add {
                    width,
                    height,
                    refresh_hz,
                } => match add(width, height, refresh_hz, false) {
                    // Safe for cleanup does not mean the viewer got a new display.
                    Ok(None) => Err("displayUnavailable".into()),
                    result => result,
                },
                VddOp::Remove { monitor_id } => vdd_control::remove_virtual_monitor(monitor_id)
                    .map(|()| None)
                    .map_err(|e| vdd_error_code(&e.to_string())),
            };
            if applied.is_ok() {
                refresh.request();
            }
            if let Ok(Some(_)) = applied {
                auto.complete(&applied);
            } else if let (Ok(None), VddOp::Remove { monitor_id }) = (&applied, r.op) {
                shared_c
                    .temporary_vdd
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .forget(monitor_id);
            }
            (applied, Some(probe_display_inventory()), auto)
        })
        .await?;
        let retry = next_auto.0 > 0 && next_auto.0 < auto.0 && matches!(result, Ok(None));
        auto = next_auto;
        if req_id.is_none() && (result.is_err() || retry) {
            // Do not consume another attempt immediately after a slow, cancelled hotplug.
            tick.reset();
        }
        if let Some(st) = status {
            if st.display_count > 0 {
                auto = HeadlessAuto::new(false);
            }
            inventory.send_replace(Some(st));
        }
        if let Some(request_id) = req_id {
            responses
                .send(WireMessage::VirtualDisplayResult {
                    request_id,
                    ok: result.is_ok(),
                    monitor_id: result.as_ref().ok().copied().flatten(),
                    code: result.err(),
                })
                .await
                .map_err(|_| "Session ended".to_owned())?;
        }
    }
}

// SetThreadDesktop must never affect a reusable runtime thread.
pub(super) async fn wake_display(allow_uac: bool) -> Result<(), String> {
    // That moves the pointer of whoever runs the tests.
    if cfg!(test) {
        return Ok(());
    }
    let (tx, rx) = oneshot::channel();
    thread::Builder::new()
        .name("svc-display-wake".into())
        .spawn(move || {
            tailnet_desk_input::wake_console_display(allow_uac);
            let _ = tx.send(());
        })
        .map_err(|_| "Display wake thread unavailable".to_owned())?;
    rx.await.map_err(|_| "Display wake failed".to_owned())
}

async fn run_desktop_supervisor(
    shared: Arc<SessionShared>,
    input: InputActor,
    responses: mpsc::Sender<WireMessage>,
    snapshot: watch::Sender<Arc<SessionSnapshot>>,
    mut layouts: watch::Receiver<Vec<MonitorInfo>>,
    inventory: watch::Receiver<Option<VirtualDisplayStatus>>,
) -> Result<(), String> {
    let mut stable = DesktopStability::default();
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let dynamic = shared.has_ext(EXT_VIRTUAL_DISPLAY);
    let mut prev_policy = VddPermissions::default();
    let mut last_barrier = Instant::now();
    let mut announced_initial = false;
    let mut legacy_held = false;
    let mut last_keep_awake = Instant::now();
    let mut last_wake: Option<Instant> = None;

    loop {
        if announced_initial {
            tick.tick().await;
        } else {
            tick.reset();
        }
        let old = snapshot.borrow().clone();
        let allow_uac = shared.allows_uac_control();
        let observed = crate::console_desktop();
        // Identity loss uses the existing held epoch and recovery barrier.
        // Preserve the real secure-desktop state for console-only viewers.
        let observed = if shared.scope_held() && is_desktop_controllable(observed, allow_uac) {
            DesktopKind::Unknown
        } else {
            observed
        };
        shared.observe_file_desktop(observed);
        if last_keep_awake.elapsed() >= Duration::from_secs(25) {
            tailnet_desk_input::keep_display_awake();
            last_keep_awake = Instant::now();
        }
        if observed == DesktopKind::ScreenSaver
            && last_wake.is_none_or(|when| when.elapsed() >= Duration::from_secs(2))
        {
            last_wake = Some(Instant::now());
            tokio::spawn(wake_display(allow_uac));
        }
        input.update_policy(allow_uac);
        if !shared.has_ext(EXT_DESKTOP_STATE) {
            // A legacy viewer cannot acknowledge a new desktop. Gate a missing
            // observation until the watchdog verifies the original console.
            if observed == DesktopKind::Unknown {
                shared.scope_held.store(true, Ordering::Release);
                shared.curtain.disable("secureDesktop");
                shared.privacy.close_media();
                if !legacy_held {
                    let _ = input.release_all().await;
                }
            } else if observed != DesktopKind::Default {
                return Err("Interactive desktop unavailable".into());
            }
            legacy_held = observed == DesktopKind::Unknown;
            announced_initial = true;
            continue;
        }
        let was_held = !is_desktop_controllable(old.desktop, old.allow_uac);
        let desktop = if !announced_initial {
            observed
        } else {
            stable.observe(was_held, old.desktop, observed, allow_uac)
        };
        let held = !is_desktop_controllable(desktop, allow_uac);
        let desktop_changed = desktop != old.desktop || allow_uac != old.allow_uac;
        if held && !desktop_changed && announced_initial {
            continue;
        }
        let force_layout = !held && dynamic && layouts.has_changed().unwrap_or(false);
        let monitors = if !held && dynamic {
            layouts.borrow_and_update().clone()
        } else {
            old.monitors.clone()
        };
        let allow_remote_vdd = shared.options().allow_remote_vdd_control;
        let view_only = shared.is_view_only();
        let policy = compute_vdd_permissions(
            inventory.borrow().as_ref(),
            &monitors,
            allow_remote_vdd && !view_only,
            desktop,
        );
        let monitors_changed = dynamic && !held && (force_layout || monitors != old.monitors);
        let policy_changed = dynamic && !held && prev_policy != policy;
        let full_transition = !announced_initial || desktop_changed || monitors_changed;

        if !full_transition {
            if policy_changed {
                // VDD capability/policy updates without desktop, UAC, or monitor
                // changes must NOT set `desktop_held = true` or bump `MediaGate`.
                shared.update_vdd_permissions(policy.clone());
                responses
                    .send(monitor_layout_message(&old, &policy))
                    .await
                    .map_err(|_| "Session ended".to_owned())?;
                prev_policy = policy;
                continue;
            }
            if !held
                && last_barrier.elapsed() >= Duration::from_secs(1)
                && !shared.privacy.paused()
                && shared.is_held()
            {
                responses
                    .send(WireMessage::StateBarrier { epoch: old.epoch })
                    .await
                    .map_err(|_| "Session ended".to_owned())?;
                last_barrier = Instant::now();
            }
            continue;
        }

        let layout_changed = dynamic && !held;
        let plan = plan_desktop_transition(
            &old,
            desktop,
            allow_uac,
            monitors,
            inventory.borrow().as_ref(),
            allow_remote_vdd,
            view_only,
            dynamic,
            layout_changed,
        )?;

        // Publish the barrier before yielding to the control reader. Until ACK,
        // neither old coordinates nor new input can enter the next epoch.
        shared.apply_transition(
            plan.next.epoch,
            plan.next.desktop,
            plan.next.allow_uac,
            plan.held,
            true,
            if plan.held {
                VddPermissions::default()
            } else {
                policy.clone()
            },
        );
        plan.prepare_input(&input, &snapshot).await;

        let mut next_snapshot = (!plan.held).then(|| Arc::new(plan.next));
        for msg in plan.messages {
            if matches!(msg, WireMessage::StateBarrier { .. }) {
                // Publish the new epoch snapshot AFTER DesktopStateChanged/MonitorLayoutChanged
                // are queued in `responses` (preserving wire ordering), and BEFORE StateBarrier
                // can reach the viewer so an immediate AckState never observes a stale epoch.
                if let Some(next) = next_snapshot.take() {
                    snapshot.send_replace(next);
                }
                last_barrier = Instant::now();
            }
            responses
                .send(msg)
                .await
                .map_err(|_| "Session ended".to_owned())?;
        }

        if let Some(next) = next_snapshot.take() {
            snapshot.send_replace(next);
        }
        prev_policy = policy;
        announced_initial = true;
    }
}

/// A key-up may be behind a partial frame or a blocked reply. Only receiving
/// another message starts a new idle interval.
struct ControlIo<'a> {
    input: &'a InputActor,
    responses: &'a mpsc::Sender<WireMessage>,
    last: Instant,
    released: bool,
}

impl ControlIo<'_> {
    fn received(&mut self) {
        self.last = Instant::now();
        self.released = false;
    }

    async fn release(&mut self) -> Result<(), String> {
        let _ = timeout_at(self.last + HOST_IDLE, self.input.release_all())
            .await
            .map_err(|_| HEARTBEAT_LOST)?;
        self.released = true;
        Ok(())
    }

    async fn wait<T>(
        &mut self,
        operation: impl Future<Output = Result<T, String>>,
    ) -> Result<T, String> {
        // Keep the partial frame or the sender's place in line across soft idle.
        tokio::pin!(operation);
        if !self.released {
            let soft = self.last + HOST_SOFT_IDLE;
            if Instant::now() < soft {
                if let Ok(result) = timeout_at(soft, &mut operation).await {
                    return result;
                }
            }
            self.release().await?;
        }
        let hard = self.last + HOST_IDLE;
        if Instant::now() >= hard {
            return Err(HEARTBEAT_LOST.into());
        }
        timeout_at(hard, operation)
            .await
            .map_err(|_| HEARTBEAT_LOST)?
    }

    async fn reply(&mut self, message: WireMessage) -> Result<(), String> {
        let responses = self.responses;
        self.wait(async {
            responses
                .send(message)
                .await
                .map_err(|_| "Session ended".into())
        })
        .await
    }
}

fn valid_quick_action_chord(steps: &[KeyChordStep]) -> bool {
    if steps.len() < 4 || is_forbidden_key_chord(steps) {
        return false;
    }
    let down = &steps[..steps.len() / 2];
    // Reserve the local pause shortcut for the console operator.
    let has_scan = |code: u16| down.iter().any(|key| key.scancode == code);
    if has_scan(0x1d) && has_scan(0x38) && (has_scan(0x2a) || has_scan(0x36)) && has_scan(0x19) {
        return false;
    }
    let win = down.iter().any(|s| {
        matches!(s.scancode & 0xff, 0x5b | 0x5c) || matches!(s.virtual_key, Some(0x5b | 0x5c))
    });
    if win
        && down
            .iter()
            .any(|s| s.scancode & 0xff == 0x26 || s.virtual_key == Some(0x4c))
    {
        return false;
    }
    down.iter().enumerate().all(|(i, key)| {
        let modifier = matches!(key.scancode, 0x1d | 0x38 | 0x2a | 0x36 | 0x5b | 0x5c);
        modifier == (i + 1 < down.len())
    })
}

struct QuickActions {
    negotiated: bool,
    recent: VecDeque<Instant>,
}

impl QuickActions {
    fn check(
        &mut self,
        desktop: DesktopKind,
        live: DesktopKind,
        input_bounds: Option<VirtualDesktopBounds>,
        wire_len: usize,
        steps: &[KeyChordStep],
        now: Instant,
    ) -> Result<VirtualDesktopBounds, (ErrorCode, &'static str)> {
        if !self.negotiated {
            return Err((ErrorCode::Unauthorized, "Key chord not negotiated"));
        }
        let bounds = input_bounds
            .filter(|_| desktop == DesktopKind::Default && live == DesktopKind::Default)
            .ok_or((
                ErrorCode::Unauthorized,
                "Quick actions require active user desktop",
            ))?;
        self.recent
            .retain(|&sent| now.duration_since(sent) < Duration::from_secs(1));
        if self.recent.len() >= 5 {
            return Err((ErrorCode::RateLimited, "Quick action rate limit exceeded"));
        }
        self.recent.push_back(now);
        if wire_len > 2048 + FRAME_HEADER_LEN || !valid_quick_action_chord(steps) {
            return Err((ErrorCode::ProtocolMismatch, "Invalid quick action"));
        }
        Ok(bounds)
    }
}

/// What the viewer is told if its clipboard content or request was not admitted.
fn clipboard_refusal(admitted: Result<(), QueueError>) -> Option<&'static str> {
    match admitted {
        Ok(()) => None,
        // Only the clipboard is lost. Screen and control must go on.
        Err(QueueError::Closed) => Some(clipboard_answer::REFUSED),
        Err(QueueError::Full) => Some(clipboard_answer::BUSY),
    }
}

/// Refuses a monitor change that arrives while the screen is not shared.
fn held_monitor_response(
    message: &WireMessage,
    held: bool,
    multi: bool,
    active: &[u32],
) -> Option<WireMessage> {
    if !held
        || !multi
        || !matches!(
            message,
            WireMessage::SessionControl(ControlCommand::SetActiveMonitors { .. })
        )
    {
        return None;
    }
    // The codec requires at least one ID in ActiveMonitors.
    Some(if active.is_empty() {
        WireMessage::Error {
            code: ErrorCode::CaptureUnavailable,
            message: "No active monitors".into(),
        }
    } else {
        WireMessage::ActiveMonitors {
            monitor_ids: active.to_vec(),
            cause: MonitorChangeCause::Rejected,
            code: Some(ErrorCode::Unauthorized),
        }
    })
}

async fn capture_control(
    ctl: &mpsc::Sender<CaptureCommand>,
    refresh: &super::video::CaptureRefresh,
    command: ControlCommand,
    asked: AskedAt,
) -> Result<(), String> {
    // Preserve ordered monitor acknowledgements and the latest quality setting.
    // Wake a parked consumer before awaiting capacity, and again after enqueue.
    if ctl.capacity() == 0 {
        refresh.wake();
    }
    ctl.send(CaptureCommand { command, asked })
        .await
        .map_err(|_| "Capture stopped".to_owned())?;
    refresh.wake();
    Ok(())
}

/// What the viewer is told. Only a policy that is really off may be named: the user
/// would otherwise go and change a setting that is already right.
fn sas_failure(error: &crate::ServiceError) -> &'static str {
    use crate::ServiceError::{AccessDenied, SasPolicyDisabled};
    let policy_off = match error {
        SasPolicyDisabled => true,
        // The answer of the Session 0 service, which reports its error as text.
        AccessDenied(message) => *message == SasPolicyDisabled.to_string(),
        _ => false,
    };
    if policy_off {
        "SoftwareSASGeneration policy is not enabled"
    } else {
        SAS_NOT_SENT
    }
}

const SAS_NOT_SENT: &str = "Ctrl+Alt+Del could not be sent";

/// Invokes `SendSAS(FALSE)` from Session 0 LocalSystem.
///
/// Windows ignores `SendSAS(FALSE)` when called from an interactive user session
/// (Session >= 1), even under a `LocalSystem` token. Because `--host-worker`
/// runs in the active console session, delegate the call over the verified
/// SYSTEM service pipe to the Session 0 `TailnetDeskSvc` parent.
fn trigger_sas() -> Result<(), crate::ServiceError> {
    if !crate::check_software_sas_policy()? {
        return Err(crate::ServiceError::SasPolicyDisabled);
    }
    if crate::is_running_as_system() && crate::desktop::current_session() != Some(0) {
        let req = tailnet_desk_protocol::ServiceIpcRequest::SendSas {
            session_id: crate::desktop::current_session(),
        };
        return match crate::ServiceIpcClient::default_pipe().request(&req)? {
            tailnet_desk_protocol::ServiceIpcResponse::Ack { .. } => Ok(()),
            tailnet_desk_protocol::ServiceIpcResponse::Error { message, .. } => {
                Err(crate::ServiceError::AccessDenied(message))
            }
            _ => Err(crate::ServiceError::Win32(
                "Unexpected SendSas service response".into(),
            )),
        };
    }
    send_sas(false)
}

#[allow(clippy::too_many_arguments)]
async fn read_session_controls(
    reader: &mut (impl AsyncRead + Unpin),
    shared: Arc<SessionShared>,
    ctl: mpsc::Sender<CaptureCommand>,
    input: InputActor,
    responses: mpsc::Sender<WireMessage>,
    current_rx: watch::Receiver<Arc<SessionSnapshot>>,
    clipboard: Arc<ClipboardWorker>,
    vdd_tx: mpsc::Sender<VddRequest>,
    refresh: super::video::CaptureRefresh,
) -> Result<(), String> {
    crate::window_move::WindowMoves::with_reader(|window_moves| {
        control_loop(
            reader,
            shared,
            ctl,
            input,
            responses,
            current_rx,
            clipboard,
            vdd_tx,
            refresh,
            window_moves,
        )
    })
    .await
}

#[allow(clippy::too_many_arguments)]
async fn control_loop(
    reader: &mut (impl AsyncRead + Unpin),
    shared: Arc<SessionShared>,
    ctl: mpsc::Sender<CaptureCommand>,
    input: InputActor,
    responses: mpsc::Sender<WireMessage>,
    mut current_rx: watch::Receiver<Arc<SessionSnapshot>>,
    clipboard: Arc<ClipboardWorker>,
    vdd_tx: mpsc::Sender<VddRequest>,
    refresh: super::video::CaptureRefresh,
    mut window_moves: crate::window_move::MoveQueue,
) -> Result<(), String> {
    use tailnet_desk_protocol::transfer_reason;

    let mut current = current_rx.borrow().clone();
    let mut bounds = VirtualDesktopBounds::from_monitors(&current.monitors).ok();
    let desktop_state = shared.has_ext(EXT_DESKTOP_STATE);
    let vdd = shared.has_ext(EXT_VIRTUAL_DISPLAY);
    let multi = shared.has_ext(EXT_MULTI_MONITOR_STREAM);
    let can_move = multi && desktop_state && shared.has_ext(tailnet_desk_protocol::EXT_MOVE_WINDOW);
    let can_suppress_edge_snap = shared.has_ext(EXT_SUPPRESS_EDGE_SNAP);
    let allow_clip_img = shared.has_ext(EXT_CLIPBOARD_IMAGE);
    let allow_clip_sync = shared.has_ext(EXT_CLIPBOARD_SYNC);
    let mut images = allow_clip_img.then(ClipboardImageAssembler::new);
    let mut actions = QuickActions {
        negotiated: shared.has_ext(EXT_QUICK_ACTION_CHORD),
        recent: VecDeque::new(),
    };
    // The viewer has to send it again.
    let dropped = |asked, answer| {
        clipboard.lost();
        shared.refusals.upload(asked, answer);
    };
    let mut io = ControlIo {
        input: &input,
        responses: &responses,
        last: Instant::now(),
        released: false,
    };
    let mut privacy = shared.privacy.subscribe();
    let mut aim = Aim::default();
    let mut screens = shared.unseen.subscribe();

    loop {
        // Never cancel a partially read TLS frame on a local pause.
        let packet = {
            let read = io.wait(read_session_packet(reader, MAX_CONTROL_READ_BYTES));
            tokio::pin!(read);
            loop {
                let deferred_due = shared.codec.next_deferred_due();
                tokio::select! {
                    biased;
                    _ = privacy.changed() => {
                        shared.worker_state.hide_pointer();
                        window_moves.revoke();
                        if let Some(asm) = images.as_mut() {
                            asm.clear();
                        }
                    }
                    // The viewer may send nothing more, and a button would stay down.
                    Ok(()) = screens.changed() => {
                        aim.look(&shared, &input, &current.active_ids).await;
                    }
                    _ = async {
                        match deferred_due {
                            Some(due) => {
                                tokio::time::sleep_until(tokio::time::Instant::from_std(due)).await
                            }
                            None => std::future::pending::<()>().await,
                        }
                    } => {
                        if shared.codec.poll_deferred(std::time::Instant::now()) > 0
                            && !shared.privacy.paused()
                            && !shared.is_held()
                        {
                            refresh.request_keyframe();
                        }
                    }
                    packet = &mut read => break packet?,
                }
            }
        };
        // Whatever ends a cover from here on also cancels this request, if it is one. So
        // nothing may come before this, least of all something that waits.
        let received = shared.curtain.asked();
        let file_generation = shared.privacy.generation();
        let bytes = match packet {
            SessionPacket::Frame(bytes) => bytes,
            // Only clipboard content of an impossible size is skipped like this.
            SessionPacket::Skip => {
                dropped(shared.refusals.asked_now(), clipboard_answer::REFUSED);
                continue;
            }
            SessionPacket::OversizedInput => {
                io.reply(WireMessage::Error {
                    code: ErrorCode::ProtocolMismatch,
                    message: "Input frame too large".into(),
                })
                .await?;
                continue;
            }
        };
        let asked = shared.refusals.asked_now();
        let snap = current_rx.borrow_and_update().clone();
        if !Arc::ptr_eq(&current, &snap) {
            if current.epoch != snap.epoch {
                window_moves.revoke();
                if let Some(asm) = images.as_mut() {
                    asm.clear();
                }
                bounds = VirtualDesktopBounds::from_monitors(&snap.monitors).ok();
            }
            current = snap;
        }
        let live_desktop = query_active_input_desktop().unwrap_or(DesktopKind::Unknown);
        if live_desktop != DesktopKind::Default {
            shared.worker_state.hide_pointer();
        }
        let desktop_ok = live_desktop == current.desktop
            && is_desktop_controllable(live_desktop, current.allow_uac);
        // Give legacy peers an in-band rejection for chords during a desktop change.
        let end_on_switch = !desktop_ok && !desktop_state && live_desktop != DesktopKind::Unknown;
        if end_on_switch && bytes[6] != FrameKind::Input as u8 {
            break;
        }
        let held = !desktop_ok || shared.is_held();
        let view_only = shared.is_view_only();
        if held || view_only || current.desktop != DesktopKind::Default {
            window_moves.revoke();
        }

        if is_clipboard_image_frame(&bytes) {
            if let Some(asm) = images.as_mut() {
                let barred = shared.privacy.paused() || view_only;
                if barred || held || current.desktop != DesktopKind::Default {
                    asm.clear();
                    if ends_image(&bytes) {
                        dropped(
                            asked,
                            if barred {
                                clipboard_answer::REFUSED
                            } else {
                                clipboard_answer::BUSY
                            },
                        );
                    }
                } else {
                    match asm.push_wire_frame(&bytes) {
                        Ok(Some(img)) => {
                            let admitted = clipboard.receive(
                                shared.clipboard_epoch(),
                                asked,
                                allow_clip_img,
                                ClipboardPayload::Image(ClipboardImageData {
                                    width: img.width,
                                    height: img.height,
                                    png_bytes: img.png_bytes,
                                }),
                            );
                            if let Some(answer) = clipboard_refusal(admitted) {
                                shared.refusals.upload(asked, answer);
                            }
                        }
                        Ok(None) => {}
                        Err(_) => {
                            // Also the rest of an image whose start went with the old layout.
                            asm.clear();
                            if ends_image(&bytes) {
                                dropped(asked, clipboard_answer::BUSY);
                            }
                        }
                    }
                }
            }
            io.received();
            continue;
        }

        let Some(mut message) = decode_session_message(&bytes)? else {
            dropped(asked, clipboard_answer::REFUSED);
            continue;
        };
        io.received();
        if let WireMessage::Input(event) = &mut message {
            event.restrict_edge_snap(
                can_suppress_edge_snap && !held && current.desktop == DesktopKind::Default,
            );
            input.paste_keys.asked(event);
            aim.at.asked(event, &current.active_ids);
        }
        // A move counts as refused until the input thread has carried it out. So whatever
        // drops it from here on, the buttons and the wheel wait for the next one.
        if let WireMessage::Input(InputEvent::MouseMove { .. }) = &message {
            input.move_refused().await;
        }

        // VideoCodecFeedback and SetVideoCodec are isolated from input/view-only
        // authority: ViewOnly sessions may adjust or downgrade video codecs
        // without ever elevating control permissions, and unnegotiated sessions
        // ignore both messages without dropping the connection.
        match shared
            .codec
            .handle_message(&message, std::time::Instant::now())
        {
            super::codec::CodecMessageOutcome::NotCodecMessage => {}
            super::codec::CodecMessageOutcome::HandledNoChange => continue,
            super::codec::CodecMessageOutcome::HandledRequestKeyframe => {
                if !held && !shared.privacy.paused() {
                    refresh.request_keyframe();
                }
                continue;
            }
        }

        // The viewer waits for this answer, and it may never see a short pause. One that
        // begins right after this is answered by the capture side.
        let paused = shared.privacy.paused();
        if let Some(reply) =
            held_monitor_response(&message, held || paused, multi, &current.active_ids)
        {
            shared.refusals.monitors(asked, reply);
            continue;
        }
        if let WireMessage::ClipboardText { text, .. } = &message {
            let answer = if paused
                || view_only
                || text.len() > 1024 * 1024
                || bytes.len() > MAX_CLIPBOARD_TEXT_WIRE_BYTES
            {
                Some(clipboard_answer::REFUSED)
            } else {
                (held || current.desktop != DesktopKind::Default).then_some(clipboard_answer::BUSY)
            };
            if let Some(answer) = answer {
                dropped(asked, answer);
                continue;
            }
        }
        let file_blocked = |held: bool| {
            paused
                || held
                || view_only
                || current.desktop != DesktopKind::Default
                || !shared.privacy.permits(file_generation)
        };
        match message {
            WireMessage::PointerPing {
                monitor_id,
                norm_x,
                norm_y,
            } => {
                // A visual hint never enters the input or clipboard paths.
                if !held && live_desktop == DesktopKind::Default {
                    shared
                        .pointer_ping(&current, monitor_id, norm_x, norm_y)
                        .await;
                }
                continue;
            }
            WireMessage::Input(InputEvent::ReleaseAllKeys) => {
                io.release().await?;
                continue;
            }
            // The viewer waits for an answer even if nothing may be shared right now.
            WireMessage::SessionControl(ControlCommand::RequestClipboard) => {
                if !allow_clip_sync {
                    continue;
                }
                let admitted = if held || current.desktop != DesktopKind::Default {
                    Err(QueueError::Closed)
                } else if let Some(clip_epoch) = shared.clipboard_watch_epoch() {
                    clipboard.serve_pull(clip_epoch, asked, allow_clip_img)
                } else {
                    Err(QueueError::Closed)
                };
                if let Some(answer) = clipboard_refusal(admitted) {
                    shared.refusals.pull(asked, answer);
                }
                continue;
            }
            cmd @ (WireMessage::ListDisplayModes { .. }
            | WireMessage::SetDisplayMode { .. }
            | WireMessage::ConfirmDisplayMode { .. }
            | WireMessage::RevertDisplayMode { .. }
            | WireMessage::SetHostCurtain { .. })
                if shared.has_ext(match cmd {
                    WireMessage::SetHostCurtain { .. } => super::EXT_HOST_CURTAIN,
                    _ => super::EXT_DISPLAY_MODE,
                }) =>
            {
                let owner = shared.clone();
                let layout = current.clone();
                let wake = refresh.clone();
                let tx = responses.clone();
                let generation = owner.privacy.generation();
                let task = tokio::task::spawn_blocking(move || {
                    let live = if live_desktop == DesktopKind::Default {
                        query_active_input_desktop().unwrap_or(DesktopKind::Unknown)
                    } else {
                        live_desktop
                    };
                    owner.display_command(cmd, &layout, live, generation, received, &wake, &tx)
                });
                let reply = io
                    .wait(async { task.await.map_err(|_| "Display worker stopped".into()) })
                    .await?;
                io.reply(reply).await?;
                continue;
            }
            // Reply even when a short pause never reaches the viewer.
            WireMessage::RevealReceivedFile { transfer_id }
                if shared.has_ext(tailnet_desk_protocol::EXT_REMOTE_FILE_REVEAL) =>
            {
                if file_blocked(held) {
                    io.reply(WireMessage::RevealReceivedFileResult {
                        transfer_id,
                        ok: false,
                        reason: Some(transfer_reason::DESKTOP.into()),
                    })
                    .await?;
                } else {
                    io.wait(super::files::handle_reveal_received_file(
                        transfer_id,
                        shared.clone(),
                        current_rx.clone(),
                        responses.clone(),
                        file_generation,
                    ))
                    .await?;
                }
                continue;
            }
            WireMessage::HandOffReceivedFile {
                transfer_id,
                action,
            } if shared.has_ext(tailnet_desk_protocol::EXT_REMOTE_FILE_HANDOFF) => {
                use super::files::HandOff;
                use tailnet_desk_protocol::FileHandOff;
                // A drop may only land on a monitor this viewer is watching.
                let action = match action {
                    _ if file_blocked(held) => Err(transfer_reason::DESKTOP),
                    FileHandOff::CopyPath => Ok(HandOff::CopyPath),
                    FileHandOff::Drop {
                        monitor_id,
                        norm_x,
                        norm_y,
                    } => current
                        .active_ids
                        .contains(&monitor_id)
                        .then_some(())
                        .filter(|()| !shared.unseen.hides(Some(monitor_id), &current.active_ids))
                        .and_then(|()| current.pointer_position(monitor_id, norm_x, norm_y))
                        .map(|(x, y)| HandOff::Drop { x, y })
                        .ok_or(transfer_reason::NOT_DROPPED),
                };
                match action {
                    Ok(action) => {
                        io.wait(super::files::handle_hand_off(
                            transfer_id,
                            action,
                            shared.clone(),
                            current_rx.clone(),
                            responses.clone(),
                            clipboard.clone(),
                            file_generation,
                        ))
                        .await?
                    }
                    Err(reason) => {
                        io.reply(WireMessage::HandOffReceivedFileResult {
                            transfer_id,
                            ok: false,
                            reason: Some(reason.into()),
                        })
                        .await?;
                    }
                }
                continue;
            }
            WireMessage::HostFilePick { transfer_id, token }
                if shared.has_ext(tailnet_desk_protocol::EXT_HOST_FILE_PICKER) =>
            {
                let token = Zeroizing::new(token);
                if file_blocked(held) {
                    drop(token);
                    io.wait(refuse_file(
                        &responses,
                        transfer_id,
                        transfer_reason::DESKTOP,
                    ))
                    .await?;
                } else {
                    io.wait(super::files::handle_host_pick(
                        transfer_id,
                        token,
                        shared.clone(),
                        current_rx.clone(),
                        responses.clone(),
                        file_generation,
                    ))
                    .await?;
                }
                continue;
            }
            WireMessage::FileOffer {
                transfer_id,
                file_name,
                size_bytes,
                sha256_hex,
                token,
                copy_path_to_clipboard,
            } if shared.has_ext(EXT_FILE_TRANSFER) => {
                let token = Zeroizing::new(token);
                let held = !desktop_ok || shared.files_held();
                if file_blocked(held) {
                    drop(token);
                    io.wait(refuse_file(
                        &responses,
                        transfer_id,
                        transfer_reason::DESKTOP,
                    ))
                    .await?;
                } else {
                    io.wait(handle_file_offer(
                        IncomingOffer {
                            transfer_id,
                            file_name,
                            size_bytes,
                            sha256_hex,
                            token,
                            copy_path_to_clipboard,
                        },
                        shared.clone(),
                        current_rx.clone(),
                        responses.clone(),
                        file_generation,
                        clipboard.clone(),
                    ))
                    .await?;
                }
                continue;
            }
            WireMessage::SessionControl(ControlCommand::SendSas) if desktop_state => {}
            // A paused, negotiated move still needs a refusal and a spent ID.
            WireMessage::WindowMove { .. } if can_move => {}
            WireMessage::Ping { .. }
            | WireMessage::AckState { .. }
            | WireMessage::RememberDevice { .. }
            | WireMessage::SessionControl(
                ControlCommand::Disconnect { .. }
                | ControlCommand::SetViewOnly { view_only: true }
                | ControlCommand::SetQuality { .. },
            ) => {}
            _ if paused => continue,
            _ => {}
        }

        // The paste chord follows its clipboard payload on this stream. Let the clipboard
        // thread publish that payload first. This is a no-op unless one is in flight.
        if matches!(&message, WireMessage::Input(event) if may_paste(event))
            && !clipboard.commits().is_idle()
        {
            let generation = shared.privacy.generation();
            clipboard.commits().wait(COMMIT_WAIT).await;
            if !shared.privacy.permits(generation)
                || shared.is_held()
                || shared.is_view_only()
                || current_rx.borrow().epoch != current.epoch
            {
                continue;
            }
        }
        // That payload did not get there, or not in time. Only the press is dropped: a
        // release of a key that is not down does no harm.
        let pastes =
            matches!(&message, WireMessage::Input(event) if input.paste_keys.pastes(event));
        if pastes && clipboard.commits().would_paste_old(clipboard_sequence) {
            continue;
        }
        match message {
            WireMessage::Input(InputEvent::KeyChord { steps }) => {
                aim.look(&shared, &input, &current.active_ids).await;
                let result = match actions.check(
                    current.desktop,
                    live_desktop,
                    bounds.filter(|_| !held && !view_only && !aim.unseen),
                    bytes.len(),
                    &steps,
                    io.last,
                ) {
                    Ok(bounds) => {
                        let chord = InputEvent::KeyChord { steps };
                        input
                            .inject(chord, &current, bounds)
                            .await
                            .map_err(|_| (ErrorCode::Internal, "Quick action failed"))
                    }
                    Err(err) => Err(err),
                };
                if let Err((code, message)) = result {
                    io.reply(WireMessage::Error {
                        code,
                        message: message.into(),
                    })
                    .await?;
                }
            }
            _ if end_on_switch => break,
            WireMessage::WindowMove { request } if can_move => {
                let generation = file_generation;
                let scope = crate::window_move::MoveScope {
                    epoch: current.epoch,
                    foreground: shared.has_ext(tailnet_desk_protocol::EXT_MOVE_FOREGROUND_WINDOW),
                    allowed: !paused
                        && !held
                        && !view_only
                        && shared.privacy.permits(generation)
                        && bounds.is_some()
                        && current.desktop == DesktopKind::Default,
                    monitors: current.monitors.clone(),
                    active_ids: current.active_ids.clone(),
                };
                let snapshot = current.clone();
                let live = current_rx.clone();
                let policy = shared.clone();
                let refusal = window_moves.submit(request, scope, &responses, move || {
                    let latest = live.borrow().clone();
                    latest.epoch == snapshot.epoch
                        && latest.active_ids == snapshot.active_ids
                        && latest.monitors == snapshot.monitors
                        && latest.desktop == DesktopKind::Default
                        && policy.privacy.permits(generation)
                        && !policy.is_held()
                        && !policy.is_view_only()
                        && policy.display_epoch() == latest.epoch
                        && query_active_input_desktop().ok() == Some(DesktopKind::Default)
                })?;
                if let Some(result) = refusal {
                    io.reply(WireMessage::WindowMoveResult { result }).await?;
                }
            }
            WireMessage::WindowMove { .. } => return Err("Window move was not negotiated".into()),
            WireMessage::RememberDevice { digest }
                if shared.has_ext(super::EXT_REMEMBER_DEVICE) =>
            {
                let expires_at_unix = io
                    .wait(shared.remember_device(digest, current.desktop, held, view_only))
                    .await?;
                io.reply(WireMessage::RememberDeviceResult { expires_at_unix })
                    .await?;
            }
            WireMessage::Ping { timestamp_ms } => {
                io.reply(WireMessage::Pong { timestamp_ms }).await?;
            }
            WireMessage::AckState { epoch } if desktop_state => {
                if epoch == current.epoch {
                    // The viewer asks for things from now on, even if the desktop cannot be
                    // read at this moment and stays held.
                    shared.refusals.acknowledged(epoch);
                    if desktop_ok {
                        shared.ack_epoch(epoch, current.desktop, current.allow_uac);
                    }
                }
            }
            WireMessage::SessionControl(ControlCommand::Disconnect { .. }) => break,
            WireMessage::SessionControl(ControlCommand::SendSas) => {
                let sent = if paused
                    || view_only
                    || !desktop_state
                    || held
                    || !current.allow_uac
                    || !shared.allows_uac_control()
                {
                    Err("SAS unavailable for this session")
                } else {
                    let policy = shared.clone();
                    let generation = policy.privacy.generation();
                    let task = tokio::task::spawn_blocking(move || {
                        if !policy.privacy.permits(generation) || policy.is_held() {
                            return Err(SAS_NOT_SENT);
                        }
                        trigger_sas().map_err(|error| {
                            tracing::warn!(%error, "Ctrl+Alt+Del could not be sent");
                            sas_failure(&error)
                        })
                    });
                    io.wait(async { Ok(task.await.unwrap_or(Err(SAS_NOT_SENT))) })
                        .await?
                };
                if let Err(message) = sent {
                    io.reply(WireMessage::Error {
                        code: ErrorCode::Unauthorized,
                        message: message.into(),
                    })
                    .await?;
                }
            }
            WireMessage::SessionControl(ControlCommand::SetViewOnly {
                view_only: next_view,
            }) if next_view || !held => {
                if next_view && view_only {
                    continue;
                }
                if next_view {
                    window_moves.revoke();
                    if let Some(asm) = images.as_mut() {
                        asm.clear();
                    }
                    io.release().await?;
                }
                let applied = if !next_view && view_only {
                    io.wait(shared.promote_control(
                        file_generation,
                        current.epoch,
                        shared.refresh_for_grant(),
                    ))
                    .await?
                } else {
                    shared.apply_view(
                        next_view,
                        super::AdmissionTags::Verified,
                        file_generation,
                        current.epoch,
                    )
                };
                if !applied {
                    io.reply(WireMessage::Error {
                        code: ErrorCode::Unauthorized,
                        message: "Fresh approval required for control".into(),
                    })
                    .await?;
                    continue;
                }
                io.wait(capture_control(
                    &ctl,
                    &refresh,
                    ControlCommand::SetViewOnly {
                        view_only: next_view,
                    },
                    asked,
                ))
                .await?;
            }
            WireMessage::AddVirtualMonitor {
                request_id,
                expected_epoch,
                width,
                height,
                refresh_hz,
            } if vdd => {
                let can = !held
                    && current.desktop == DesktopKind::Default
                    && shared.can_perform_vdd(Some(expected_epoch), true, None);
                if !can
                    || vdd_tx
                        .try_send(VddRequest {
                            generation: shared.privacy.generation(),
                            request_id: request_id.clone(),
                            expected_epoch,
                            op: VddOp::Add {
                                width,
                                height,
                                refresh_hz,
                            },
                        })
                        .is_err()
                {
                    io.reply(WireMessage::VirtualDisplayResult {
                        request_id,
                        ok: false,
                        monitor_id: None,
                        code: Some(
                            if can {
                                "busy"
                            } else if view_only || !shared.options().allow_remote_vdd_control {
                                "policyDisabled"
                            } else {
                                shared.vdd_denial()
                            }
                            .into(),
                        ),
                    })
                    .await?;
                }
            }
            WireMessage::RemoveVirtualMonitor {
                request_id,
                expected_epoch,
                monitor_id,
            } if vdd => {
                let can = !held
                    && current.desktop == DesktopKind::Default
                    && shared.can_perform_vdd(Some(expected_epoch), false, Some(monitor_id));
                if !can
                    || vdd_tx
                        .try_send(VddRequest {
                            generation: shared.privacy.generation(),
                            request_id: request_id.clone(),
                            expected_epoch,
                            op: VddOp::Remove { monitor_id },
                        })
                        .is_err()
                {
                    io.reply(WireMessage::VirtualDisplayResult {
                        request_id,
                        ok: false,
                        monitor_id: None,
                        code: Some(
                            if can {
                                "busy"
                            } else if view_only || !shared.options().allow_remote_vdd_control {
                                "policyDisabled"
                            } else if current
                                .monitors
                                .iter()
                                .any(|m| m.id == monitor_id && m.is_primary)
                            {
                                "primaryMonitor"
                            } else {
                                "displayUnavailable"
                            }
                            .into(),
                        ),
                    })
                    .await?;
                }
            }
            // Older viewers can still send this frame. Never look up a source or
            // cancel a local receive with the same ID.
            WireMessage::FilePullRequest { transfer_id, .. } => {
                let refusal = if shared
                    .file_registry()
                    .has_receive(&shared.session_id, &transfer_id)
                {
                    WireMessage::Error {
                        code: ErrorCode::ProtocolMismatch,
                        message: "Pull unavailable".into(),
                    }
                } else {
                    WireMessage::FileCancel {
                        transfer_id,
                        reason: "Pull unavailable".into(),
                    }
                };
                io.reply(refusal).await?;
            }
            WireMessage::FileCancel { transfer_id, .. } if shared.has_ext(EXT_FILE_TRANSFER) => {
                shared.cancel_file_transfer(&transfer_id);
            }
            WireMessage::SessionControl(cmd @ ControlCommand::RequestKeyframe) if desktop_ok => {
                io.wait(capture_control(&ctl, &refresh, cmd, asked)).await?;
            }
            WireMessage::SessionControl(cmd @ ControlCommand::SetQuality { .. }) => {
                io.wait(capture_control(&ctl, &refresh, cmd, asked)).await?;
            }
            // It can be held for this one message only, and then nobody else lets go.
            WireMessage::Input(event) if held && lets_go(&event) => input.let_go(event).await,
            _ if held => continue,
            WireMessage::Input(_) if view_only || bounds.is_none() => continue,
            WireMessage::Input(event) => {
                aim.look(&shared, &input, &current.active_ids).await;
                if aim.unseen {
                    // Buttons and the wheel are dropped behind this, but not the release of
                    // what is down. A move to a monitor that is seen gets the pointer out.
                    match &event {
                        InputEvent::MouseMove { monitor_id, .. }
                            if !(shared.unseen).hides(Some(*monitor_id), &current.active_ids) => {}
                        InputEvent::MouseMove { .. }
                        | InputEvent::Key { pressed: true, .. }
                        | InputEvent::UnicodeChar { pressed: true, .. } => {
                            aim.wake(current.allow_uac);
                            continue;
                        }
                        _ => {}
                    }
                }
                if let InputEvent::MouseMove {
                    monitor_id,
                    norm_x,
                    norm_y,
                } = &event
                {
                    if !current.active_ids.contains(monitor_id)
                        || !current.monitors.iter().any(|m| m.id == *monitor_id)
                        || !(0.0..=1.0).contains(norm_x)
                        || !(0.0..=1.0).contains(norm_y)
                    {
                        continue;
                    }
                }
                let Some(vbounds) = bounds else { continue };
                let event_kind = input_event_kind(&event);
                let release = lets_go(&event).then(|| event.clone());
                let moves = matches!(event, InputEvent::MouseMove { .. });
                match input.inject(event, &current, vbounds).await {
                    Ok(()) if moves => aim.at.arrived(),
                    Ok(()) => {}
                    Err(err) => {
                        shared.record_input_inject_failure(event_kind, &err);
                        if let Some(release) = release {
                            input.let_go(release).await;
                        }
                    }
                }
            }
            WireMessage::SessionControl(cmd @ ControlCommand::SetActiveMonitors { .. })
                if multi =>
            {
                io.release().await?;
                io.wait(capture_control(&ctl, &refresh, cmd, asked)).await?;
            }
            WireMessage::SessionControl(cmd @ ControlCommand::SelectMonitor { monitor_id }) => {
                if !multi && !current.monitors.iter().any(|m| m.id == monitor_id) {
                    return Err("Unknown monitor".into());
                }
                io.release().await?;
                io.wait(capture_control(&ctl, &refresh, cmd, asked)).await?;
            }
            WireMessage::ClipboardText { text, .. } => {
                let admitted = clipboard.receive(
                    shared.clipboard_epoch(),
                    asked,
                    allow_clip_img,
                    ClipboardPayload::Text(text),
                );
                if let Some(answer) = clipboard_refusal(admitted) {
                    shared.refusals.upload(asked, answer);
                }
            }
            _ => return Err("Unsupported or unauthorized command".into()),
        }
    }
    Ok(())
}

fn verification_error(error: &TailnetError) -> &'static str {
    match error {
        TailnetError::TailscaleUnavailable(_)
        | TailnetError::TailscaleTimeout
        | TailnetError::Parse(_) => PEER_UNAVAILABLE,
        _ => "Peer identity changed",
    }
}

pub(super) async fn lookup_peer(ip: Ipv4Addr) -> Result<VerifiedPeer, TailnetError> {
    tokio::task::spawn_blocking(move || {
        CliTailscaleClient::new()
            .with_timeout(BACKGROUND_CLI_TIMEOUT)
            .verify_peer(ip)
    })
    .await
    .unwrap_or_else(|e| Err(TailnetError::TailscaleUnavailable(e.to_string())))
}

pub(super) enum TagRefresh {
    Admission,
    Grant,
}

/// Only admission (including resume) seeds a new live transport. Refresh tags
/// seen on TLS even if the host is not restricted yet. An unavailable optional
/// lookup preserves the original identity and expiry, but never its old tags.
pub(super) async fn refresh_tagged_peer<F: Future<Output = Result<VerifiedPeer, TailnetError>>>(
    store: &store::HostStore,
    peer: &VerifiedPeer,
    purpose: TagRefresh,
    verify: impl FnOnce(Ipv4Addr) -> F,
) -> Result<Option<VerifiedPeer>, String> {
    let policy = store.peer_tag_policy().map_err(|_| "Connection declined")?;
    let required = policy.is_restricted();
    if !required && (peer.tags.is_empty() || matches!(purpose, TagRefresh::Grant)) {
        return Ok(None);
    }
    let current = match verify(peer.tailscale_ip).await {
        Ok(current) => current,
        Err(error) if !required && verification_error(&error) == PEER_UNAVAILABLE => {
            return Ok(None)
        }
        Err(_) => return Err("Connection declined".into()),
    };
    if !super::same_peer(peer, &current)
        || current.verified_at_unix < peer.verified_at_unix
        || current.is_expired(now_unix())
        || !policy.permits(
            &current.tailnet_name,
            current.tag_evidence_suffix(),
            &current.tags,
        )
    {
        return Err("Connection declined".into());
    }
    Ok(Some(current))
}

pub(super) async fn reverify_peer<F: Future<Output = Result<VerifiedPeer, TailnetError>>>(
    shared: &SessionShared,
    mut lookup: impl FnMut(Ipv4Addr) -> F,
) -> Result<(), String> {
    let mut renewed = None;
    loop {
        let peer = renewed.as_ref().unwrap_or(&shared.peer);
        let expires_at = peer.verified_at_unix.saturating_add(peer.ttl_secs);
        let delay = expires_at.saturating_sub(now_unix()).min(45);
        tokio::time::sleep(Duration::from_secs(delay)).await;
        let checked = verify_with_retry(
            peer,
            || lookup(peer.tailscale_ip),
            || {
                shared
                    .worker_state
                    .record_peer_check(shared, None, now_unix())
            },
        )
        .await?;
        if let Some(mut current) = checked {
            if !shared
                .worker_state
                .record_peer_check(shared, Some(&mut current), now_unix())
            {
                return Err("Connection declined".into());
            }
            renewed = Some(current);
        }
    }
}

/// `None` preserves only the old identity and expiry, never its tags. The first
/// unavailable lookup is terminal when the host requires proof of membership.
async fn verify_with_retry<F: Future<Output = Result<VerifiedPeer, TailnetError>>>(
    peer: &VerifiedPeer,
    mut verify: impl FnMut() -> F,
    mut allow_grace: impl FnMut() -> bool,
) -> Result<Option<VerifiedPeer>, String> {
    // A first lookup may renew an expired proof. Neither a retry's backoff nor
    // the lookup itself may keep a session alive past the original expiry.
    let expires_ms = peer
        .verified_at_unix
        .saturating_add(peer.ttl_secs)
        .saturating_mul(1000);
    let deadline =
        Instant::now() + Duration::from_millis(expires_ms.saturating_sub(super::now_unix_ms()));
    let expired = || Instant::now() >= deadline || peer.is_expired(now_unix());
    let mut slow = false;
    for delay in [0u64, 1, 2, 5] {
        let answer = if delay == 0 {
            verify().await
        } else {
            let wake = Instant::now() + Duration::from_secs(delay);
            if wake >= deadline || peer.is_expired(now_unix()) {
                return Err(PEER_UNAVAILABLE.into());
            }
            tokio::time::sleep_until(wake).await;
            if expired() {
                return Err(PEER_UNAVAILABLE.into());
            }
            match timeout_at(deadline, verify()).await {
                Ok(answer) if !expired() => answer,
                _ => return Err(PEER_UNAVAILABLE.into()),
            }
        };
        match answer {
            Ok(checked) => {
                if !super::same_peer(peer, &checked) || checked.is_expired(now_unix()) {
                    return Err("Peer identity changed".into());
                }
                return Ok(Some(checked));
            }
            Err(_) if !allow_grace() => return Err("Connection declined".into()),
            Err(TailnetError::TailscaleTimeout) => slow = true,
            Err(e) if e.is_offline_peer(peer) => return Err(CONNECTION_CLOSED.into()),
            Err(e) if !is_transient_error(verification_error(&e)) => {
                return Err("Peer identity changed".into())
            }
            Err(_) => slow = false,
        }
    }
    if slow && !expired() {
        return Ok(None);
    }
    Err(PEER_UNAVAILABLE.into())
}

pub(super) struct ActiveSessionArgs<S> {
    pub(super) stream: S,
    pub(super) source: MultiMonitorCaptureManager,
    pub(super) monitors: Vec<MonitorInfo>,
    pub(super) capabilities: Vec<Capability>,
    pub(super) resumed: bool,
    pub(super) shared: Arc<SessionShared>,
    pub(super) cancel_rx: oneshot::Receiver<crate::HostStop>,
}

// Also runs when the listener aborts the session future on a scope change.
struct SessionGuard<'a>(&'a SessionShared);

impl Drop for SessionGuard<'_> {
    fn drop(&mut self) {
        self.0.ended.store(true, Ordering::Release);
        self.0.curtain.disable_silent();
        self.0.privacy.close_media();
        self.0.worker_state.hide_pointer();
        let mut inner = self.0.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.desktop_held = true;
        inner.layout_pause = false;
        self.0.privacy.invalidate_clipboard();
        drop(inner);
        let modes = self
            .0
            .temporary_vdd
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .display
            .pending
            .clone();
        modes.cancel();
        self.0.file_registry().end_session(&self.0.session_id);
    }
}

/// Runs the clipboard watcher and degrades clipboard cleanly if the background
/// clipboard OS thread exits, instead of terminating the active remote session
/// with `Ok(())` (which would wipe `SessionResume`).
async fn run_clipboard_watcher_with<F>(watcher: F)
where
    F: std::future::Future<Output = ()>,
{
    watcher.await;
    tracing::warn!("clipboard watcher exited; degrading clipboard for remainder of session");
    std::future::pending::<()>().await;
}

/// Subscribes before `start` runs. The input thread remembers the pause generation
/// it starts with, so a toggle during startup must still reach the caller.
fn watch_privacy_before<T>(
    privacy: &super::display::PrivacyGate,
    start: impl FnOnce() -> T,
) -> (watch::Receiver<u64>, T) {
    let updates = privacy.subscribe();
    (updates, start())
}

pub(super) async fn run_active_session<S>(args: ActiveSessionArgs<S>) -> Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let ActiveSessionArgs {
        stream,
        source,
        monitors,
        capabilities,
        resumed,
        shared,
        mut cancel_rx,
    } = args;

    // Ends the whole session on every way out. Dropped before the keys are released.
    let session_guard = SessionGuard(&shared);
    let _hotkey = super::hotkey::Hotkey::start(&shared.worker_state, &shared.temporary_vdd);
    let allow_uac = shared.allows_uac_control();
    let tagged = shared.has_ext(EXT_MULTI_MONITOR_STREAM);
    let dynamic = shared.has_ext(EXT_VIRTUAL_DISPLAY);
    let clip_sync = shared.has_ext(EXT_CLIPBOARD_SYNC);
    let clip_img = shared.has_ext(EXT_CLIPBOARD_IMAGE);
    let h264 = capabilities.contains(&Capability::H264AnnexB);
    // Prime read-only VDD inventory in parallel with display wake so the initial
    // epoch=1 barrier already carries real VDD permissions instead of emitting a
    // spurious enumerationError barrier followed 50-200ms later by epoch=2.
    let initial_inventory = if dynamic {
        let probe = on_vdd_thread(probe_display_inventory);
        let (wake_res, probed) = tokio::join!(
            wake_display(allow_uac),
            timeout(Duration::from_millis(500), probe),
        );
        wake_res?;
        probed.ok().and_then(Result::ok)
    } else {
        wake_display(allow_uac).await?;
        None
    };
    let mut initial = SessionSnapshot::initial(monitors.clone(), allow_uac);
    if shared.has_ext(EXT_DESKTOP_STATE) {
        initial.desktop = crate::console_desktop();
    }
    shared
        .privacy
        .sync_desktop(initial.desktop, allow_uac, false);
    let initial_snapshot = Arc::new(initial);
    let (snapshot_tx, snapshot_rx) = watch::channel(initial_snapshot);
    let (layouts_tx, layouts_rx) = watch::channel(monitors.clone());
    let has_initial_inventory = initial_inventory.is_some();
    let (inventory_tx, inventory_rx) = watch::channel(initial_inventory);
    let (responses_tx, responses_rx) = mpsc::channel(32);
    let (ctl_tx, ctl_rx) = mpsc::channel(64);
    let (vdd_tx, vdd_rx) = mpsc::channel(2);
    // Each queue entry now covers a whole clipboard payload, including all image chunks.
    let (clip_out_tx, clip_out_rx) = mpsc::channel::<OutboundClipBatch>(1);
    let (mut cap_tx, writer_rx) = video_channel();
    cap_tx.unseen = shared.unseen.clone();

    let (mut privacy_updates, input) = watch_privacy_before(&shared.privacy, || {
        InputActor::spawn(allow_uac, shared.scope_held.clone(), shared.privacy.clone())
    });
    let input = input?;
    shared
        .worker_state
        .attach_input(&shared.scope_held, input.releaser());
    let clipboard = Arc::new(ClipboardWorker::spawn(
        shared.clone(),
        snapshot_tx.subscribe(),
        clip_out_tx,
    )?);

    let bridge = VideoBridge {
        snapshot: snapshot_tx.clone(),
        layouts: layouts_tx,
        scope_held: shared.scope_held.clone(),
        privacy: shared.privacy.clone(),
    };
    let refresh = spawn_capture_thread(
        source,
        CaptureParams {
            view_only: shared.is_view_only(),
            allow_uac,
            h264,
            codec: shared.codec.clone(),
            cursor_state_negotiated: shared.has_ext(super::EXT_HOST_CURSOR_STATE),
            breaker: shared.breaker(),
            tagged,
            dynamic,
        },
        ctl_rx,
        cap_tx,
        bridge,
    )?;

    let mut restored_rx = snapshot_tx.subscribe();
    let wait_for_restore = resumed && !monitors.is_empty();
    let initial_headless = monitors.is_empty();
    let skip_initial_vdd_tick = has_initial_inventory && !initial_headless;
    let (mut reader, writer) = tokio::io::split(stream);
    let mut writer = crate::HostSessionWriter::new(writer);

    let result = tokio::select! {
        biased;
        cause = &mut cancel_rx => {
            if let Ok(cause) = cause {
                writer.finish(cause).await;
            }
            Ok(())
        },
        // Release keys independently of a blocked control reader or display driver.
        _ = async {
            while privacy_updates.changed().await.is_ok() {
                refresh.wake();
                let _ = input.release_all().await;
            }
        } => Err("Session ended".into()),
        r = reverify_peer(&shared, lookup_peer) => r,
        r = run_desktop_supervisor(
            shared.clone(),
            input.clone(),
            responses_tx.clone(),
            snapshot_tx.clone(),
            layouts_rx,
            inventory_rx,
        ) => r,
        r = async {
            if wait_for_restore {
                let _ = timeout(Duration::from_secs(3), restored_rx.changed()).await;
            }
            run_vdd_manager(
                shared.clone(),
                initial_headless,
                skip_initial_vdd_tick,
                refresh.clone(),
                vdd_rx,
                inventory_tx,
                responses_tx.clone(),
            )
            .await
        }, if dynamic => r,
        r = read_session_controls(
            &mut reader,
            shared.clone(),
            ctl_tx,
            input.clone(),
            responses_tx.clone(),
            snapshot_rx,
            clipboard.clone(),
            vdd_tx,
            refresh.clone(),
        ) => r,
        r = write_session_packets(
            &mut writer,
            writer_rx,
            responses_rx,
            shared.clone(),
            snapshot_tx.clone(),
            tagged,
            h264,
            clip_out_rx,
            Some(refresh.clone()),
        ) => r,
        _ = run_clipboard_watcher_with(watch_clipboard(clipboard.clone(), clip_img)), if clip_sync => Ok(()),
    };

    drop(session_guard);
    let _ = input.release_all().await;
    result
}

fn can_remove_displays() -> bool {
    // Tests take over the queued IDs instead of mutating the live desktop.
    !cfg!(test)
        && crate::console_desktop() == DesktopKind::Default
        && tailnet_desk_capture::DisplayModeSession::ended_restored()
}

// Restoration and removal each get at most the normal grace. Only a confirmed
// in-flight add can leave extra time between them, within the original deadline.
fn vdd_cleanup_left(total: Duration, pending: bool, elapsed: Duration) -> Duration {
    let grace = total.min(super::DISPLAY_CLEANUP_AT_EXIT);
    let budget = if pending { total } else { grace };
    grace.min(budget.saturating_sub(elapsed))
}

/// Keep shutdown acknowledgements available while the driver is busy. Then drain
/// any teardown on the control thread before deciding that the queue is empty.
pub(super) fn wait_for_display_cleanup(
    state: &WorkerState,
    limit: Duration,
    finish_control: impl FnOnce(),
) -> bool {
    // A driver restart may use the full add budget. Do not spend the removal
    // grace while the output's identity is still being established.
    let limit = limit.min(super::PENDING_VDD_AT_EXIT);
    let pending = state.display_adds.start_exit();
    let add_wait = pending.map_or(Duration::ZERO, |start| {
        tracing::info!(target: super::STATE_CHANGE, code = "pendingVddWait");
        limit
            .saturating_sub(super::DISPLAY_CLEANUP_AT_EXIT)
            .saturating_sub(start.elapsed())
    });
    let added = state.display_adds.wait(add_wait);
    finish_control();
    let start = pending.unwrap_or_else(std::time::Instant::now);
    let remaining = || vdd_cleanup_left(limit, pending.is_some(), start.elapsed());
    // A late driver result can still hand off an ID during the removal grace.
    // Spend only what is left of the original deadline, including the pipe drain.
    let added = added || (pending.is_some() && state.display_adds.wait(remaining()));
    let confirmed = !state.display_adds.unconfirmed();
    let restored = state.display_restores.wait(remaining());
    // A locked or switching desktop may return within the grace period. Only
    // the removal thread tests authority; this wait never performs a change.
    let removed = restored && state.leftovers.wait(remaining(), || true);
    if pending.is_some() {
        let code = if !added {
            "pendingVddAddTimeout"
        } else if !confirmed {
            "pendingVddUnconfirmed"
        } else if !restored {
            "pendingVddRestoreTimeout"
        } else if !removed {
            "pendingVddLeftovers"
        } else {
            "pendingVddClean"
        };
        tracing::info!(target: super::STATE_CHANGE, code = code);
    }
    added && confirmed && removed
}

/// Locking the PC right after a disconnect must not leave them behind.
pub(super) fn cleanup_temporary_vdd(
    leftovers: &vdd_control::Leftovers<()>,
    restores: &Arc<super::display::PendingWork>,
    ids: Vec<u32>,
) {
    if ids.is_empty() {
        return;
    }
    let restores = restores.clone();
    leftovers.remove_later(
        ids.into_iter().map(|id| (id, ())).collect(),
        move || restores.wait(super::DISPLAY_CLEANUP_AT_EXIT) && can_remove_displays(),
        vdd_control::remove_added_monitor,
    );
}

#[cfg(test)]
#[test]
fn vdd_cleanup_reserves_only_unused_add_time_after_mode_restore() {
    let total = super::PENDING_VDD_AT_EXIT;
    let grace = super::DISPLAY_CLEANUP_AT_EXIT;
    let half = grace / 2;
    assert_eq!(vdd_cleanup_left(total, false, half), grace - half);
    assert_eq!(vdd_cleanup_left(total, true, half), grace);
    assert_eq!(vdd_cleanup_left(total, true, total - half), half);
    assert!(vdd_cleanup_left(total, true, total).is_zero());
}

#[cfg(test)]
#[test]
fn only_a_disabled_policy_is_reported_as_one() {
    use crate::ServiceError::{AccessDenied, SasPolicyDisabled, Win32};
    const POLICY: &str = "SoftwareSASGeneration policy is not enabled";
    assert_eq!(sas_failure(&SasPolicyDisabled), POLICY);
    // The same refusal after it went through the service pipe.
    assert_eq!(
        sas_failure(&AccessDenied(SasPolicyDisabled.to_string())),
        POLICY
    );
    for error in [
        AccessDenied("no active console".into()),
        AccessDenied("pipe authorization required".into()),
        Win32("SendSAS export missing".into()),
    ] {
        assert_eq!(sas_failure(&error), SAS_NOT_SENT);
    }
}

#[cfg(test)]
pub(super) struct ControlConsole {
    _service: store::simulated::Service,
    desktop: Option<DesktopKind>,
}

#[cfg(test)]
impl Drop for ControlConsole {
    fn drop(&mut self) {
        crate::desktop::SIMULATED_DESKTOP.set(self.desktop);
    }
}

#[cfg(test)]
pub(super) fn control_console(state: &WorkerState) -> ControlConsole {
    use crate::{desktop::SIMULATED_DESKTOP, store::SettingsScope};

    let console = ControlConsole {
        _service: store::simulated::Service::start(Some(SettingsScope::Console([1; 32]))),
        desktop: SIMULATED_DESKTOP.replace(Some(DesktopKind::Default)),
    };
    state
        .store
        .save_config_in_scope(
            SettingsScope::Admin,
            &store::HostConfig {
                enabled: true,
                ..Default::default()
            },
        )
        .unwrap();
    console
}

#[cfg(test)]
pub(super) fn control_fixture() -> (SessionShared, std::path::PathBuf, ControlConsole) {
    use tailnet_desk_protocol::AuthMode;
    let (dir, state) = super::tests::temp_worker_state("control");
    let console = control_console(&state);
    let (shared, _) = super::tests::ticketed_session(
        &state,
        &super::tests::sample_peer(),
        AuthMode::HostApprovalPopup,
        vec![EXT_CLIPBOARD_SYNC.into(), EXT_CLIPBOARD_IMAGE.into()],
    );
    (
        shared.with_auth_context(AuthMode::HostApprovalPopup, false),
        dir,
        console,
    )
}

#[cfg(test)]
pub(super) fn clipboard_fixture() -> (SessionShared, std::path::PathBuf) {
    clipboard_fixture_with_desktop_state(false, true)
}

#[cfg(test)]
pub(super) fn clipboard_fixture_with_desktop_state(
    desktop_state: bool,
    share: bool,
) -> (SessionShared, std::path::PathBuf) {
    let dir =
        std::env::temp_dir().join(format!("tnd-svc-sess-clip-{:016x}", rand::random::<u64>()));
    let worker_state = Arc::new(WorkerState::new(store::HostStore::for_dir(
        dir.clone(),
        false,
    )));
    let peer = VerifiedPeer {
        peer_id: "viewer-1".into(),
        tailnet_name: "office.ts.net".into(),
        tags: vec![],
        tags_verified: true,
        tailscale_ip: std::net::Ipv4Addr::new(100, 64, 0, 5),
        host_name: "viewer".into(),
        dns_name: "viewer.office.ts.net".into(),
        verified_at_unix: now_unix(),
        ttl_secs: 300,
    };
    let mut extensions = vec![EXT_CLIPBOARD_SYNC.into(), EXT_CLIPBOARD_IMAGE.into()];
    if desktop_state {
        extensions.push(EXT_DESKTOP_STATE.into());
    }
    let mut options = worker_state.options();
    options.share_clipboard_to_viewer = share;
    worker_state.set_options(options);
    let shared = SessionShared::new(
        "sess-1".into(),
        peer,
        extensions,
        false,
        worker_state,
        Arc::default(),
    );
    (shared, dir)
}

fn input_event_kind(event: &InputEvent) -> &'static str {
    match event {
        InputEvent::KeyChord { .. } => "key_chord",
        InputEvent::Key { .. } => "key",
        InputEvent::UnicodeChar { .. } => "unicode_char",
        InputEvent::MouseMove { .. } => "mouse_move",
        InputEvent::MouseButton { .. } => "mouse_button",
        InputEvent::MouseWheel { .. } => "mouse_wheel",
        InputEvent::ReleaseAllKeys => "release_all_keys",
    }
}

fn should_log_input_failure(count: u64) -> bool {
    count == 1 || count == 10 || (count > 0 && count.is_multiple_of(50))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pointer_coordinates_cover_negative_origins_inclusive_edges_and_checked_arithmetic() {
        let mut monitors = sample_monitors();
        let mut left = monitors[0].clone();
        left.id = 2;
        left.origin_x = -1920;
        left.origin_y = -200;
        left.is_primary = false;
        monitors.push(left);
        let mut layout = SessionSnapshot::initial(monitors, true);
        assert_eq!(
            layout.pointer_position(1, 10_000, 10_000),
            Some((1919, 1079))
        );
        assert_eq!(layout.pointer_position(2, 0, 0), Some((-1920, -200)));
        assert_eq!(layout.pointer_position(2, 5000, 5000), Some((-960, 340)));
        assert_eq!(layout.pointer_position(2, 10_000, 10_000), Some((-1, 879)));
        assert_eq!(layout.pointer_position(3, 0, 0), None);
        assert_eq!(layout.pointer_position(2, 10_001, 1), None);
        assert_eq!(layout.pointer_position(1, 1, u16::MAX), None);
        layout.monitors[0].origin_x = i32::MAX;
        assert_eq!(layout.pointer_position(1, 10_000, 1), None);
        layout.monitors[1].height = 0;
        assert_eq!(layout.pointer_position(2, 0, 0), None);
    }

    #[tokio::test]
    async fn pointer_is_never_started_for_unnegotiated_disabled_paused_or_secure_desktops() {
        let (mut shared, dir) = clipboard_fixture();
        let mut layout = SessionSnapshot::initial(sample_monitors(), true);
        shared.pointer_ping(&layout, 1, 1, 1).await;
        assert!(shared.worker_state.pointer.get().is_none());
        shared
            .extensions
            .push(super::super::EXT_GHOST_POINTER.into());
        let mut opts = shared.options();
        opts.allow_ghost_pointer = false;
        shared.worker_state.set_options(opts.clone());
        shared.pointer_ping(&layout, 1, 1, 1).await;
        opts.allow_ghost_pointer = true;
        shared.worker_state.set_options(opts);
        shared.privacy.set(true);
        shared.pointer_ping(&layout, 1, 1, 1).await;
        shared.privacy.set(false);
        for desktop in [
            DesktopKind::Unknown,
            DesktopKind::Winlogon,
            DesktopKind::ScreenSaver,
        ] {
            layout.desktop = desktop;
            shared.pointer_ping(&layout, 1, 1, 1).await;
        }
        assert!(shared.worker_state.pointer.get().is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_control_request_cannot_outlive_a_pause_or_a_desktop_switch() {
        let (shared, dir, _console) = control_fixture();
        assert!(shared.set_view_only(true));
        let request = |generation, epoch| {
            shared.apply_view(
                false,
                super::super::AdmissionTags::Verified,
                generation,
                epoch,
            )
        };
        let before = shared.privacy.generation();
        let old = shared.display_epoch();
        shared.privacy.set(true);
        shared.privacy.set(false);
        assert!(!request(before, old));
        assert!(shared.is_view_only());
        assert!(!shared.allows_clipboard_receive(shared.clipboard_epoch()));

        let current = shared.privacy.generation();
        shared.apply_transition(
            old + 1,
            DesktopKind::Default,
            false,
            false,
            true,
            VddPermissions::default(),
        );
        assert!(!request(current, old + 1));
        shared.ack_epoch_with(old + 1, DesktopKind::Default, false, || 0);
        assert!(!request(current, old));
        assert!(shared.is_view_only());
        assert!(request(current, old + 1));
        assert!(!shared.is_view_only());
        assert!(shared.allows_clipboard_receive(shared.clipboard_epoch()));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn peer_and_one_time_view_limits_cannot_be_upgraded_by_session_control() {
        for one_time in [true, false] {
            let (shared, dir, _console) = control_fixture();
            assert!(shared.set_view_only(true));
            let shared = shared.with_access_limits(one_time, true);
            assert!(!shared.set_view_only(false));
            assert!(shared.summary().view_only);
            if one_time {
                assert!(!shared.can_remember);
                assert_eq!(
                    shared
                        .remember_device([7; 32], DesktopKind::Default, false, true)
                        .await
                        .unwrap(),
                    None
                );
            }
            let _ = std::fs::remove_dir_all(dir);
        }
        // A resumed one-time session that is only viewing by choice may go back.
        let (shared, dir, _console) = control_fixture();
        assert!(shared.set_view_only(true));
        let shared = shared.with_access_limits(true, false);
        assert!(shared.set_view_only(false));
        assert!(!shared.is_view_only());
        std::fs::remove_dir_all(dir).unwrap();
        // Already view-only at the time of a policy edit: retain the session
        // but check the live cap on every request for control.
        let (shared, dir, _console) = control_fixture();
        assert!(shared.set_view_only(true));
        let peer = &shared.peer;
        shared
            .worker_state
            .store
            .set_peer_view_only(
                &peer.tailnet_name,
                &peer.peer_id,
                &peer.host_name,
                &peer.tailscale_ip.to_string(),
                true,
            )
            .unwrap();
        assert!(!shared.set_view_only(false));
        assert!(shared.is_view_only());
        assert!(!shared.view_only_capped());
        shared
            .worker_state
            .store
            .set_peer_view_only(
                &peer.tailnet_name,
                &peer.peer_id,
                &peer.host_name,
                &peer.tailscale_ip.to_string(),
                false,
            )
            .unwrap();
        assert!(shared.set_view_only(false));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn peer_tag_policy_lease_expiry_preserves_view_but_denies_control_and_resume() {
        use super::super::tests::{
            remember_active_device, sample_peer, temp_worker_state, ticketed_session,
        };
        use tailnet_desk_protocol::{AuthMode, PeerTagPolicy, DEVICE_GRANT_TTL_SECS};
        let (dir, state) = temp_worker_state("live-credential-expiry");
        let _console = control_console(&state);
        let mut peer = sample_peer();
        peer.tags.push("tag:office".into());
        let (shared, mut stop) =
            ticketed_session(&state, &peer, AuthMode::RememberedDevice, vec![]);
        let devices =
            remember_active_device(&state, now_unix() - DEVICE_GRANT_TTL_SECS - 60, false);
        let shared = shared
            .with_devices(devices.clone(), None)
            .with_auth_context(AuthMode::RememberedDevice, false);
        assert!(shared.set_view_only(true));
        store::SettingsScope::Admin
            .with_request(|| {
                state.store.change_peer_tag_policy(&PeerTagPolicy {
                    network: peer.tailnet_name.clone(),
                    dns_suffix: peer.tag_dns_suffix().into(),
                    tags: peer.tags.clone(),
                    ..Default::default()
                })
            })
            .unwrap();
        assert!(!devices.permits_resume_for(&peer, now_unix()));
        assert!(state.record_peer_check(&shared, Some(&mut peer), now_unix()));
        let result = shared
            .promote_control(
                shared.privacy.generation(),
                shared.display_epoch(),
                std::future::ready(Ok(Some(peer.clone()))),
            )
            .await;
        assert_eq!(result, Ok(false));
        assert!(shared.is_view_only());
        assert!(matches!(
            stop.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        state.store.set_remember_policy(false).unwrap();
        assert!(!state.record_peer_check(&shared, Some(&mut peer), now_unix()));
        state.finish_session(&shared.session_id);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn peer_tag_policy_capped_control_is_refused_before_lookup_without_losing_view() {
        let (shared, dir, _console) = control_fixture();
        assert!(shared.set_view_only(true));
        let peer = &shared.peer;
        let store = shared.store();
        super::super::tests::set_cap(&shared.worker_state, peer, true);
        let mut policy = tailnet_desk_protocol::PeerTagPolicy {
            network: peer.tailnet_name.clone(),
            dns_suffix: peer.tag_dns_suffix().into(),
            blocked_tags: vec!["tag:guest".into()],
            ..Default::default()
        };
        for paused in [false, true] {
            if paused {
                policy.inactive_tags.clone_from(&policy.blocked_tags);
            }
            store::SettingsScope::Admin
                .with_request(|| store.change_peer_tag_policy(&policy))
                .unwrap();
            assert!(!shared
                .promote_control(shared.privacy.generation(), shared.display_epoch(), async {
                    panic!("a capped viewer must not start a lookup")
                })
                .await
                .unwrap());
            let inner = shared.worker_state.inner.lock().unwrap();
            assert_eq!(&inner.active.as_ref().unwrap().peer, peer);
            assert!(inner.resume.as_ref().unwrap().view_only);
            assert!(shared.is_view_only());
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn deferred_remember_consumes_early_held_and_mismatched_requests() {
        use tailnet_desk_protocol::AuthMode;
        for (desktop, held, view_only) in [
            (DesktopKind::Winlogon, false, false),
            (DesktopKind::Default, true, false),
            (DesktopKind::Default, false, true),
        ] {
            let (mut shared, dir) = clipboard_fixture();
            let store = shared.worker_state.store.clone();
            store.set_remember_policy(true).unwrap();
            let deferred = store::WinlogonAttempt::prepare(
                store.clone(),
                &shared.peer,
                Some("host"),
                &"f".repeat(64),
                false,
                now_unix(),
            )
            .unwrap()
            .authenticated(AuthMode::UnattendedPin, DesktopKind::Winlogon, now_unix())
            .unwrap();
            let slot = RememberSlot::DeferredWinlogon(deferred);
            assert_eq!(slot.until(), None);
            shared = shared.with_devices(store::DeviceSession::default(), Some(slot));
            assert_eq!(
                shared
                    .remember_device([3; 32], desktop, held, view_only)
                    .await
                    .unwrap(),
                None
            );
            assert!(shared.remember_offer.lock().unwrap().is_none());
            assert_eq!(
                shared
                    .remember_device([3; 32], DesktopKind::Default, false, false)
                    .await
                    .unwrap(),
                None
            );
            assert!(store.device_access(now_unix()).unwrap().devices.is_empty());
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_monitor_change_that_meets_a_pause_is_still_known_after_it() {
        let (shared, dir) = clipboard_fixture();
        let mut monitors = sample_monitors();
        monitors.push(MonitorInfo {
            id: 2,
            is_primary: false,
            ..monitors[0].clone()
        });
        let (snapshot, _) = watch::channel(Arc::new(SessionSnapshot::initial(monitors, false)));
        let epoch = snapshot.borrow().epoch;
        shared.inner.lock().unwrap().desktop_held = false;

        shared.privacy.set(true);
        shared.apply_subscription(epoch, vec![2], &snapshot);
        assert!(shared.is_held(), "the pause must keep blocking input");
        shared.privacy.set(false);
        assert_eq!(snapshot.borrow().active_ids, [2]);

        // A desktop or scope the viewer may not use still changes nothing.
        shared.inner.lock().unwrap().desktop_held = true;
        shared.apply_subscription(epoch, vec![1], &snapshot);
        shared.inner.lock().unwrap().desktop_held = false;
        shared.scope_held.store(true, Ordering::Release);
        shared.apply_subscription(epoch, vec![1], &snapshot);
        assert_eq!(snapshot.borrow().active_ids, [2]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn held_selection_replies_before_filtering_controls() {
        let request = WireMessage::SessionControl(ControlCommand::SetActiveMonitors {
            monitor_ids: vec![7],
        });
        for active in [&[3, 1][..], &[]] {
            let reply = held_monitor_response(&request, true, true, active).unwrap();
            let wire = encode_wire_message(&reply).unwrap();
            let decoded = decode_wire_message(&wire).unwrap().0;
            if active.is_empty() {
                assert!(matches!(
                    decoded,
                    WireMessage::Error {
                        code: ErrorCode::CaptureUnavailable,
                        ..
                    }
                ));
            } else {
                assert_eq!(
                    decoded,
                    WireMessage::ActiveMonitors {
                        monitor_ids: active.to_vec(),
                        cause: MonitorChangeCause::Rejected,
                        code: Some(ErrorCode::Unauthorized),
                    }
                );
            }
            assert!(held_monitor_response(&request, false, true, active).is_none());
            assert!(held_monitor_response(&request, true, false, active).is_none());
        }
    }

    #[test]
    fn only_cli_lookup_failures_allow_peer_reverification_grace() {
        for error in [
            TailnetError::TailscaleUnavailable("timeout".into()),
            TailnetError::TailscaleTimeout,
            TailnetError::Parse("status".into()),
        ] {
            assert!(is_transient_error(verification_error(&error)));
        }
        for error in [
            TailnetError::PeerNotVerified("expired".into()),
            TailnetError::VerificationExpired,
        ] {
            assert_eq!(verification_error(&error), "Peer identity changed");
            assert!(!is_transient_error(verification_error(&error)));
        }
    }

    #[tokio::test]
    async fn peer_tag_policy_refresh_after_approval_requires_current_identity_and_membership() {
        use std::future::ready;
        let (mut shared, dir) = clipboard_fixture();
        shared.peer.tags = vec!["tag:old".into()];
        let peer = &shared.peer;
        let store = shared.store();
        let mut untagged = peer.clone();
        untagged.tags.clear();
        for (purpose, expected) in [
            (TagRefresh::Admission, &untagged),
            (TagRefresh::Grant, peer),
        ] {
            assert!(refresh_tagged_peer(store, expected, purpose, |_| async {
                panic!("unexpected unrestricted lookup")
            })
            .await
            .unwrap()
            .is_none());
        }
        let check = |answer| {
            refresh_tagged_peer(store, peer, TagRefresh::Admission, move |_| ready(answer))
        };
        assert_eq!(check(Ok(untagged.clone())).await.unwrap(), Some(untagged));
        let mut changed = peer.clone();
        changed.dns_name = "other.different.ts.net".into();
        assert!(check(Ok(changed)).await.is_err());
        let mut stale = peer.clone();
        stale.verified_at_unix -= 1;
        assert!(check(Ok(stale)).await.is_err());
        assert!(check(Err(TailnetError::TailscaleTimeout))
            .await
            .unwrap()
            .is_none());
        store
            .change_peer_tag_policy(&tailnet_desk_protocol::PeerTagPolicy {
                network: peer.tailnet_name.clone(),
                dns_suffix: "office.ts.net".into(),
                tags: vec!["tag:old".into(), "tag:team".into()],
                inactive_tags: vec!["tag:old".into()],
                ..Default::default()
            })
            .unwrap();

        assert!(check(Ok(peer.clone())).await.is_err());
        let mut current = peer.clone();
        current.tags = vec!["tag:other".into(), "tag:team".into()];
        current.dns_name = "renamed.Office.TS.Net.".into();
        assert_eq!(
            check(Ok(current.clone())).await.unwrap().as_ref(),
            Some(&current)
        );
        for change in ["tags", "address", "network", "dns", "id", "expiry"] {
            let mut changed = current.clone();
            match change {
                "tags" => changed.tags.clear(),
                "address" => changed.tailscale_ip = Ipv4Addr::new(100, 64, 0, 42),
                "network" => changed.tailnet_name = "different".into(),
                "dns" => changed.dns_name = "viewer.another.ts.net".into(),
                "id" => changed.peer_id = "reassigned".into(),
                _ => changed.ttl_secs = 0,
            }
            assert!(check(Ok(changed)).await.is_err(), "{change}");
        }
        assert!(check(Err(TailnetError::TailscaleTimeout)).await.is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(start_paused = true)]
    async fn peer_tag_policy_expired_lookup_still_checks_once_without_retrying() {
        use std::future::ready;
        let mut peer = super::super::tests::sample_peer();
        peer.verified_at_unix -= peer.ttl_secs;
        let offline = TailnetError::PeerOffline {
            peer_id: peer.peer_id.clone(),
            tailnet_name: peer.tailnet_name.clone(),
            ip: peer.tailscale_ip,
        };
        for (failure, grace, expected) in [
            (
                TailnetError::TailscaleUnavailable("down".into()),
                true,
                PEER_UNAVAILABLE,
            ),
            (TailnetError::Parse("status".into()), true, PEER_UNAVAILABLE),
            (TailnetError::TailscaleTimeout, true, PEER_UNAVAILABLE),
            (offline, true, "Connection closed"),
            (
                TailnetError::PeerNotVerified("gone".into()),
                true,
                "Peer identity changed",
            ),
            (
                TailnetError::Parse("status".into()),
                false,
                "Connection declined",
            ),
        ] {
            let mut failure = Some(failure);
            let start = Instant::now();
            let error = verify_with_retry(
                &peer,
                || ready(Err(failure.take().expect("retry after expiry"))),
                || grace,
            )
            .await
            .unwrap_err();
            assert!(failure.is_none());
            assert_eq!(Instant::now(), start);
            assert_eq!(error, expected);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn peer_tag_policy_retry_backoff_and_lookup_both_fit_the_original_ttl() {
        let mut peer = super::super::tests::sample_peer();
        // A one-second backoff cannot finish before this proof expires.
        peer.ttl_secs = 1;
        let mut calls = 0;
        let start = Instant::now();
        let error = verify_with_retry(
            &peer,
            || {
                calls += 1;
                std::future::ready(Err(TailnetError::Parse("status".into())))
            },
            || true,
        )
        .await
        .unwrap_err();
        assert_eq!(error, PEER_UNAVAILABLE);
        assert_eq!(calls, 1);
        assert_eq!(Instant::now(), start);

        // Here the retry can start, but its result would arrive too late.
        peer.ttl_secs = 5;
        let mut calls = 0;
        let lookup = verify_with_retry(
            &peer,
            || {
                calls += 1;
                let retry = calls > 1;
                let current = &peer;
                async move {
                    if !retry {
                        return Err(TailnetError::TailscaleUnavailable("down".into()));
                    }
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    Ok(current.clone())
                }
            },
            || true,
        );
        let error = timeout(Duration::from_secs(6), lookup)
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(error, PEER_UNAVAILABLE);
        assert_eq!(calls, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn slow_cli_keeps_a_session_only_within_its_last_verification() {
        use std::future::ready;
        let peer = VerifiedPeer {
            peer_id: "viewer".into(),
            tailnet_name: "office.ts.net".into(),
            tags: vec![],
            tags_verified: true,
            tailscale_ip: "100.64.0.15".parse().unwrap(),
            host_name: "laptop".into(),
            dns_name: "laptop.office.ts.net".into(),
            verified_at_unix: now_unix(),
            ttl_secs: 300,
        };
        let timeout = || ready(Err(TailnetError::TailscaleTimeout));
        // The old verification carries over unrenewed, so it still runs out.
        assert_eq!(
            verify_with_retry(&peer, timeout, || true).await.unwrap(),
            None
        );
        let mut stale = peer.clone();
        stale.verified_at_unix -= 300;
        let error = verify_with_retry(&stale, timeout, || true)
            .await
            .unwrap_err();
        assert_eq!(error, "Peer verification unavailable");

        // A fresh answer replaces it, even when the previous one had run out.
        assert_eq!(
            verify_with_retry(&stale, || ready(Ok(peer.clone())), || true)
                .await
                .unwrap(),
            Some(peer.clone())
        );

        // Timeouts never hide a real answer that follows them.
        for (last, expected) in [
            (
                TailnetError::TailscaleUnavailable("stopped".into()),
                "Peer verification unavailable",
            ),
            (
                TailnetError::PeerNotVerified("removed".into()),
                "Peer identity changed",
            ),
        ] {
            let mut last = Some(last);
            let mut calls = 0;
            let error = verify_with_retry(
                &peer,
                || {
                    calls += 1;
                    ready(Err(if calls == 4 {
                        last.take().unwrap()
                    } else {
                        TailnetError::TailscaleTimeout
                    }))
                },
                || true,
            )
            .await
            .unwrap_err();
            assert_eq!(error, expected);
        }
    }

    fn chord(scans: &[u16]) -> Vec<KeyChordStep> {
        let downs = scans.iter().map(|&scancode| KeyChordStep {
            scancode,
            extended: matches!(scancode, 0x5b | 0x5c | 0x53),
            pressed: true,
            virtual_key: None,
        });
        downs
            .clone()
            .chain(downs.rev().map(|step| KeyChordStep {
                pressed: false,
                ..step
            }))
            .collect()
    }

    #[test]
    fn quick_actions_match_interactive_host_shortcuts() {
        for scans in [
            &[0x5b, 0x20][..],   // Win+D
            &[0x38, 0x0f],       // Alt+Tab
            &[0x1d, 0x2a, 0x01], // Ctrl+Shift+Esc
            &[0x38, 0x3e],       // Alt+F4
        ] {
            assert!(valid_quick_action_chord(&chord(scans)));
        }
        for scans in [
            &[][..],
            &[0x20],
            &[0x1d, 0x38, 0x53],
            &[0x1d, 0x38, 0x2a, 0x19],
            &[0x5b, 0x26],
            &[0x5c, 0x26],
            &[0x1d, 0x36],
            &[0x20, 0x0f],
            &[0x38, 0x20, 0x0f],
        ] {
            assert!(!valid_quick_action_chord(&chord(scans)));
        }
        for (first, last) in [(Some(0x5c), Some(0x4c)), (Some(0x5b), None)] {
            let mut alias = chord(&[0x1d, if last.is_some() { 0x20 } else { 0x26 }]);
            for (step, vk) in alias.iter_mut().zip([first, last, last, first]) {
                step.virtual_key = vk;
            }
            assert!(!valid_quick_action_chord(&alias));
        }
        let mut broken = chord(&[0x38, 0x0f]);
        broken.swap(2, 3);
        assert!(!valid_quick_action_chord(&broken));
    }

    #[tokio::test]
    async fn frame_reservation_failure_leaves_the_body_unread_and_ends_the_connection() {
        let body = b"unread body".as_slice();
        for (size, limit, expected) in [
            (0, 4, "Invalid frame"),
            (5, 4, "Invalid frame"),
            (usize::MAX, usize::MAX, "Invalid frame"),
            // Vec rejects this capacity before asking the allocator for memory.
            (
                usize::MAX - FRAME_HEADER_LEN,
                usize::MAX,
                "Frame allocation failed",
            ),
        ] {
            let mut reader = body;
            let mut failed = false;
            let result = read_body(&mut reader, [0; FRAME_HEADER_LEN], size, limit, || {
                failed = true;
            })
            .await;
            assert_eq!(result.err().as_deref(), Some(expected));
            assert_eq!(failed, expected == "Frame allocation failed");
            assert_eq!(reader, body);
            assert!(!is_transient_error(expected));
        }

        let request = WireMessage::AuthRequest {
            mode: tailnet_desk_protocol::AuthMode::HostApprovalPopup,
            pin_or_token: None,
            otp_code: None,
            requester_label: "viewer".into(),
        };
        let bytes = encode_wire_message(&request).unwrap();
        let limit = bytes.len() - FRAME_HEADER_LEN;
        let packet = read_packet(&mut bytes.as_slice(), limit).await.unwrap();
        assert!(matches!(packet, Packet::Sensitive(_)));
        assert_eq!(read_pre_auth(&mut bytes.as_slice()).await.unwrap(), request);
        assert_eq!(
            read_packet(&mut &bytes[..bytes.len() - 1], limit)
                .await
                .err()
                .as_deref(),
            Some("Truncated frame")
        );
    }

    #[tokio::test]
    async fn oversized_input_is_discarded_only_after_auth_and_preserves_next_frame() {
        let mut bytes = encode_wire_message(&WireMessage::Input(InputEvent::KeyChord {
            steps: chord(&[0x38, 0x0f]),
        }))
        .unwrap();
        let size = 2049u32;
        bytes[8..FRAME_HEADER_LEN].copy_from_slice(&size.to_be_bytes());
        bytes.resize(FRAME_HEADER_LEN + size as usize, b' ');
        assert!(read_pre_auth(&mut bytes.as_slice()).await.is_err());
        assert!(read_session_packet(&mut bytes.as_slice(), 2048)
            .await
            .is_err());
        assert!(
            read_session_packet(&mut &bytes[..bytes.len() - 1], MAX_CONTROL_READ_BYTES)
                .await
                .is_err()
        );

        let ping = WireMessage::Ping { timestamp_ms: 42 };
        bytes.extend(encode_wire_message(&ping).unwrap());
        let mut reader = bytes.as_slice();
        assert!(matches!(
            read_session_packet(&mut reader, MAX_CONTROL_READ_BYTES).await,
            Ok(SessionPacket::OversizedInput)
        ));
        let SessionPacket::Frame(next) = read_session_packet(&mut reader, MAX_CONTROL_READ_BYTES)
            .await
            .unwrap()
        else {
            panic!("expected next frame");
        };
        assert_eq!(decode_session_message(&next).unwrap(), Some(ping));
        assert!(reader.is_empty());
    }

    #[test]
    fn quick_actions_require_negotiation_and_both_default_desktops() {
        use DesktopKind::*;
        let mut actions = QuickActions {
            negotiated: false,
            recent: VecDeque::new(),
        };
        let now = Instant::now();
        let bounds = VirtualDesktopBounds::from_monitors(&sample_monitors()).unwrap();
        let steps = chord(&[0x38, 0x0f]);
        assert_eq!(
            actions.check(Default, Default, Some(bounds), 128, &steps, now),
            Err((ErrorCode::Unauthorized, "Key chord not negotiated"))
        );
        actions.negotiated = true;
        for other in [Winlogon, ScreenSaver, Unknown] {
            for (snapshot, live) in [(Default, other), (other, Default), (other, other)] {
                assert_eq!(
                    actions.check(snapshot, live, Some(bounds), 128, &steps, now),
                    Err((
                        ErrorCode::Unauthorized,
                        "Quick actions require active user desktop"
                    ))
                );
            }
        }
        assert!(matches!(
            actions.check(Default, Default, None, 128, &steps, now),
            Err((ErrorCode::Unauthorized, _))
        ));
        assert!(actions.recent.is_empty());
        assert_eq!(
            actions.check(Default, Default, Some(bounds), 128, &steps, now),
            Ok(bounds)
        );
    }

    #[test]
    fn quick_action_limit_rolls_and_counts_invalid_attempts() {
        use DesktopKind::Default;
        let mut actions = QuickActions {
            negotiated: true,
            recent: VecDeque::new(),
        };
        let now = Instant::now();
        let bounds = VirtualDesktopBounds::from_monitors(&sample_monitors()).unwrap();
        let steps = chord(&[0x38, 0x0f]);
        let limit = 2048 + FRAME_HEADER_LEN;
        let mut check = |ms, len, keys: &[KeyChordStep]| {
            actions
                .check(
                    Default,
                    Default,
                    Some(bounds),
                    len,
                    keys,
                    now + Duration::from_millis(ms),
                )
                .map_err(|(code, _)| code)
        };
        assert_eq!(check(0, limit, &steps), Ok(bounds));
        assert_eq!(
            check(100, limit + 1, &steps),
            Err(ErrorCode::ProtocolMismatch)
        );
        assert_eq!(
            check(200, limit, &chord(&[0x5b, 0x26])),
            Err(ErrorCode::ProtocolMismatch)
        );
        assert_eq!(check(300, limit, &steps), Ok(bounds));
        assert_eq!(check(400, limit, &steps), Ok(bounds));
        assert_eq!(check(999, limit, &steps), Err(ErrorCode::RateLimited));
        assert_eq!(check(1000, limit, &steps), Ok(bounds));
        assert_eq!(check(1099, limit, &steps), Err(ErrorCode::RateLimited));
        assert_eq!(check(1100, limit, &steps), Ok(bounds));
    }

    #[test]
    fn headless_auto_retries_transient_failures_without_duplicate_additions() {
        let mut auto = HeadlessAuto::new(true);
        assert!(!auto.observe("notInstalled", 0));
        assert!(!auto.observe("enumerationError", 0));
        assert!(auto.observe("ready", 0));
        auto.complete(&Err("busy".into()));
        assert!(auto.observe("ready", 0));
        auto.complete(&Err("timeout".into()));
        assert!(!auto.observe("ready", 0));
        for result in [
            Ok(Some(1)),
            Err("policyDisabled".into()),
            Err("noFreeSlot".into()),
        ] {
            let mut auto = HeadlessAuto::new(true);
            assert!(auto.observe("ready", 0));
            auto.complete(&result);
            assert!(!auto.observe("ready", 0));
        }
        for result in [Ok(None), Err("timeout".into())] {
            let mut auto = HeadlessAuto::new(true);
            assert!(auto.observe("ready", 0));
            auto.complete(&result);
            assert!(!auto.observe("ready", 1));
            assert!(!auto.observe("ready", 0));
        }
    }

    #[test]
    fn a_cancelled_headless_add_can_retry_but_never_resets_its_budget() {
        let mut auto = HeadlessAuto::new(true);
        for _ in 0..4 {
            assert!(auto.observe("ready", 0));
            auto.complete(&Ok(None));
        }
        assert!(!auto.observe("ready", 0));
    }

    #[test]
    fn vdd_error_messages_are_reduced_to_public_codes() {
        for (message, code) in [
            ("MttVDD is not installed", "notInstalled"),
            (
                "MttVDD requires restart or device repair",
                "restartRequired",
            ),
            ("MttVDD four-display limit reached", "noFreeSlot"),
            ("no available inactive MttVDD path or driver pipe", "busy"),
            ("MttVDD pipe unavailable or busy", "busy"),
            ("cannot remove the only active display", "primaryMonitor"),
            ("virtual display change in progress", "busy"),
            ("timed out waiting for virtual display", "timeout"),
            ("unrecognized driver details", "displayUnavailable"),
        ] {
            assert_eq!(vdd_error_code(message), code);
        }
    }

    #[test]
    fn headless_winlogon_announces_waiting_layout_and_barrier() {
        let old = SessionSnapshot::initial(vec![], true);
        let plan = plan_desktop_transition(
            &old,
            DesktopKind::Winlogon,
            true,
            vec![],
            None,
            true,
            false,
            true,
            true,
        )
        .unwrap();
        assert!(matches!(
            plan.messages.as_slice(),
            [
                WireMessage::DesktopStateChanged {
                    controllable: true,
                    uipi_blocked: false,
                    ..
                },
                WireMessage::MonitorLayoutChanged {
                    availability: DisplayAvailability::WaitingDisplay,
                    ..
                },
                WireMessage::StateBarrier { epoch: 1 },
            ]
        ));
        for message in plan.messages {
            assert!(encode_wire_message(&message).is_ok());
        }
    }

    #[test]
    fn service_recovery_rejects_viewer_only_failures_and_host_denials() {
        for failure in [
            "Connection closed",
            "Truncated frame",
            "Send failed",
            "Send timeout",
            "Heartbeat lost",
            "Peer verification unavailable",
            "Frame timeout",
            "Frame send failed",
        ] {
            assert!(is_transient_error(failure), "{failure}");
        }
        for terminal in [
            "Host restarting",
            "Monitor subscription timed out",
            "Connection declined",
            "approvalTimedOut",
            "Control withdrawn",
            "Peer expired",
            "Peer verification unavailable: identity changed",
            "",
        ] {
            assert!(!is_transient_error(terminal), "{terminal}");
        }
    }

    #[test]
    fn input_start_failure_ends_session_without_resume_grace() {
        let (shared, dir) = clipboard_fixture();
        let epoch = shared.clipboard_epoch();
        let start = || {
            let _guard = SessionGuard(&shared);
            let _input = InputActor::spawn_with(false, |_, _| {
                Err(std::io::Error::other("thread creation failed"))
            })?;
            Ok::<_, String>(())
        };
        let error = start().unwrap_err();
        assert_eq!(error, "Input thread unavailable");
        assert!(!is_transient_error(&error));
        assert!(shared.is_held());
        assert_ne!(shared.clipboard_epoch(), epoch);
        let _ = std::fs::remove_dir_all(dir);
    }

    const PICK_ID: &str = "0123456789abcdef0123456789abcdef";

    fn file_requests() -> [WireMessage; 5] {
        use tailnet_desk_protocol::FileHandOff;

        [
            WireMessage::FileOffer {
                transfer_id: "file1".into(),
                file_name: "test".into(),
                size_bytes: 1,
                sha256_hex: "a".repeat(64),
                token: "b".repeat(64),
                copy_path_to_clipboard: false,
            },
            WireMessage::HostFilePick {
                transfer_id: PICK_ID.into(),
                token: "c".repeat(64),
            },
            WireMessage::RevealReceivedFile {
                transfer_id: "reveal".into(),
            },
            WireMessage::HandOffReceivedFile {
                transfer_id: "copy".into(),
                action: FileHandOff::CopyPath,
            },
            WireMessage::HandOffReceivedFile {
                transfer_id: "drop".into(),
                action: FileHandOff::Drop {
                    monitor_id: 1,
                    norm_x: 5000,
                    norm_y: 5000,
                },
            },
        ]
    }

    fn file_denials() -> [(&'static str, WireMessage); 5] {
        use tailnet_desk_protocol::{
            transfer_reason::DESKTOP, EXT_HOST_FILE_PICKER, EXT_REMOTE_FILE_HANDOFF,
            EXT_REMOTE_FILE_REVEAL,
        };

        let refused = |id: &str| WireMessage::FileAccept {
            transfer_id: id.into(),
            accepted: false,
            reason: Some(DESKTOP.into()),
            saved_name: None,
            diag: None,
        };
        let hand_off = |id: &str| WireMessage::HandOffReceivedFileResult {
            transfer_id: id.into(),
            ok: false,
            reason: Some(DESKTOP.into()),
        };
        [
            (EXT_FILE_TRANSFER, refused("file1")),
            (EXT_HOST_FILE_PICKER, refused(PICK_ID)),
            (
                EXT_REMOTE_FILE_REVEAL,
                WireMessage::RevealReceivedFileResult {
                    transfer_id: "reveal".into(),
                    ok: false,
                    reason: Some(DESKTOP.into()),
                },
            ),
            (EXT_REMOTE_FILE_HANDOFF, hand_off("copy")),
            (EXT_REMOTE_FILE_HANDOFF, hand_off("drop")),
        ]
    }

    #[tokio::test]
    async fn held_file_requests_wait_for_capacity_and_only_answer_negotiated_extensions() {
        for extension in [
            EXT_FILE_TRANSFER,
            tailnet_desk_protocol::EXT_HOST_FILE_PICKER,
            tailnet_desk_protocol::EXT_REMOTE_FILE_REVEAL,
            tailnet_desk_protocol::EXT_REMOTE_FILE_HANDOFF,
        ] {
            let (mut session, dir) = clipboard_fixture();
            session
                .extensions
                .extend([EXT_DESKTOP_STATE.into(), extension.into()]);
            session.scope_held.store(true, Ordering::Release);
            let shared = Arc::new(session);
            let mut stream = Vec::new();
            let disconnect = WireMessage::SessionControl(ControlCommand::Disconnect {
                reason: "done".into(),
            });
            for message in file_requests().into_iter().chain([disconnect]) {
                stream.extend(encode_wire_message(&message).unwrap());
            }
            let (_layout, snapshot) =
                watch::channel(Arc::new(SessionSnapshot::initial(sample_monitors(), false)));
            let (tx, mut replies) = mpsc::channel(1);
            let first = WireMessage::Pong { timestamp_ms: 1 };
            tx.send(first.clone()).await.unwrap();
            let worker =
                ClipboardWorker::spawn(shared.clone(), snapshot.clone(), mpsc::channel(1).0)
                    .unwrap();
            let mut reader = stream.as_slice();
            let read = read_session_controls(
                &mut reader,
                shared,
                mpsc::channel(1).0,
                InputActor {
                    tx: mpsc::channel(1).0,
                    allow_uac: Arc::default(),
                    paste_keys: PasteKeys::default(),
                },
                tx,
                snapshot,
                Arc::new(worker),
                mpsc::channel(1).0,
                super::super::video::CaptureRefresh::for_test(),
            );
            tokio::pin!(read);
            tokio::select! {
                biased;
                _ = &mut read => panic!("reader skipped the full response queue"),
                _ = std::future::ready(()) => {}
            }
            assert_eq!(replies.try_recv().unwrap(), first);
            let (result, actual) = tokio::join!(read, async {
                let mut messages = Vec::new();
                while let Some(message) = replies.recv().await {
                    messages.push(message);
                }
                messages
            });
            result.unwrap();
            let expected: Vec<_> = file_denials()
                .into_iter()
                .filter_map(|(ext, message)| (extension == ext).then_some(message))
                .collect();
            assert_eq!(actual, expected);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn saturated_replies_keep_order_and_the_original_heartbeat_deadline() {
        for drain in [false, true] {
            let (mut session, dir) = clipboard_fixture();
            session
                .extensions
                .extend([EXT_DESKTOP_STATE.into(), EXT_FILE_TRANSFER.into()]);
            session.scope_held.store(true, Ordering::Release);
            let (worker, _jobs) = super::super::clipboard::HeldJobs::worker(&session);
            let (_layout, snapshot) =
                watch::channel(Arc::new(SessionSnapshot::initial(sample_monitors(), false)));
            let (mut peer, mut reader) = tokio::io::duplex(4096);
            let [offer, ..] = file_requests();
            for message in [offer, WireMessage::SessionControl(ControlCommand::SendSas)] {
                peer.write_all(&encode_wire_message(&message).unwrap())
                    .await
                    .unwrap();
            }
            let (tx, mut replies) = mpsc::channel(1);
            let first = WireMessage::Pong { timestamp_ms: 1 };
            let later = WireMessage::Pong { timestamp_ms: 2 };
            tx.try_send(first.clone()).unwrap();
            let (input_tx, mut jobs) = mpsc::channel(1);
            let read = read_session_controls(
                &mut reader,
                Arc::new(session),
                mpsc::channel(1).0,
                InputActor {
                    tx: input_tx,
                    allow_uac: Arc::default(),
                    paste_keys: PasteKeys::default(),
                },
                tx.clone(),
                snapshot,
                Arc::new(worker),
                mpsc::channel(1).0,
                super::super::video::CaptureRefresh::for_test(),
            );

            // Queue another sender behind the file refusal before soft idle.
            let [(_, refusal), ..] = file_denials();
            let start = Instant::now();
            let (result, sent, ()) = tokio::join!(biased;
                timeout(HOST_SOFT_IDLE + HOST_IDLE + Duration::from_secs(1), read),
                tx.send(later.clone()),
                async {
                    for expected in [first, refusal] {
                        let waiting = Instant::now();
                        let Some(InputJob::ReleaseAll { reply }) = jobs.recv().await else {
                            panic!("missing soft-idle release");
                        };
                        assert_eq!(waiting.elapsed(), HOST_SOFT_IDLE);
                        assert_eq!(replies.try_recv(), Ok(expected));
                        reply.send(Ok(1)).unwrap();
                    }
                    // Either keep SAS blocked or let it finish and wait for another frame.
                    if drain {
                        assert_eq!(replies.recv().await, Some(later.clone()));
                    }
                }
            );
            sent.unwrap();
            assert_eq!(result.unwrap().unwrap_err(), "Heartbeat lost");
            assert_eq!(start.elapsed(), HOST_SOFT_IDLE + HOST_IDLE);
            assert!(jobs.is_empty());
            let expected = if drain {
                WireMessage::Error {
                    code: ErrorCode::Unauthorized,
                    message: "SAS unavailable for this session".into(),
                }
            } else {
                later
            };
            assert_eq!(replies.try_recv(), Ok(expected));
            assert!(replies.is_empty());
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn file_reveal_rechecks_generation_after_waiting_for_capacity() {
        let (mut session, dir) = clipboard_fixture();
        session.extensions.extend([
            EXT_FILE_TRANSFER.into(),
            tailnet_desk_protocol::EXT_REMOTE_FILE_REVEAL.into(),
        ]);
        let shared = Arc::new(session);
        let (_layout, snapshot) =
            watch::channel(Arc::new(SessionSnapshot::initial(sample_monitors(), false)));
        let (tx, mut replies) = mpsc::channel(1);
        tx.send(WireMessage::Pong { timestamp_ms: 1 })
            .await
            .unwrap();
        let reveal = super::super::files::handle_reveal_received_file(
            "reveal".into(),
            shared.clone(),
            snapshot,
            tx,
            shared.privacy.generation(),
        );
        tokio::pin!(reveal);
        tokio::select! {
            biased;
            _ = &mut reveal => panic!("reveal must wait for capacity"),
            _ = std::future::ready(()) => {}
        }
        shared.privacy.set(true);
        shared.privacy.set(false);
        assert!(matches!(replies.try_recv(), Ok(WireMessage::Pong { .. })));
        reveal.await.unwrap();
        assert_eq!(
            replies.try_recv().unwrap(),
            WireMessage::RevealReceivedFileResult {
                transfer_id: "reveal".into(),
                ok: false,
                reason: Some(tailnet_desk_protocol::transfer_reason::DESKTOP.into()),
            }
        );
        assert!(replies.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn pause_rejects_input_clipboard_files_sas_and_display_but_keeps_controls_alive() {
        let (mut session, dir) = clipboard_fixture();
        let [offer, pick, reveal, copy, drop_file] = file_requests();
        session.extensions.extend(
            [
                EXT_DESKTOP_STATE,
                EXT_MULTI_MONITOR_STREAM,
                tailnet_desk_protocol::EXT_MOVE_WINDOW,
                EXT_VIRTUAL_DISPLAY,
                EXT_FILE_TRANSFER,
                tailnet_desk_protocol::EXT_HOST_FILE_PICKER,
                tailnet_desk_protocol::EXT_REMOTE_FILE_REVEAL,
                tailnet_desk_protocol::EXT_REMOTE_FILE_HANDOFF,
                super::super::EXT_DISPLAY_MODE,
                super::super::EXT_HOST_CURTAIN,
            ]
            .map(str::to_owned),
        );
        let shared = Arc::new(session);
        shared
            .temporary_vdd
            .lock()
            .unwrap()
            .display
            .set_allowed(true);
        let old = shared.clipboard_epoch();
        shared.privacy.set(true);
        let input =
            InputActor::spawn(false, shared.scope_held.clone(), shared.privacy.clone()).unwrap();
        let layout = Arc::new(SessionSnapshot::initial(sample_monitors(), false));
        let bounds = VirtualDesktopBounds::from_monitors(&layout.monitors).unwrap();
        assert!(input
            .inject(InputEvent::ReleaseAllKeys, &layout, bounds)
            .await
            .is_err());
        assert!(matches!(
            shared.privacy_message(&layout),
            Some(WireMessage::DesktopStateChanged {
                desktop: DesktopKind::ScreenSaver,
                controllable: false,
                uipi_blocked: false,
                ..
            })
        ));
        assert!(!shared.allows_clipboard_send(old));
        assert!(!shared.allows_clipboard_receive(shared.clipboard_epoch()));
        assert!(!shared.can_perform_vdd(None, true, None));
        let mut stream = vec![];
        for cmd in [
            WireMessage::Input(InputEvent::UnicodeChar {
                ch: 'A',
                pressed: true,
            }),
            WireMessage::Input(InputEvent::ReleaseAllKeys),
            WireMessage::SessionControl(ControlCommand::SendSas),
            WireMessage::SessionControl(ControlCommand::SetViewOnly { view_only: false }),
            WireMessage::SessionControl(ControlCommand::RequestClipboard),
            WireMessage::ClipboardText {
                text: "hidden".into(),
                sequence: 3,
            },
            WireMessage::WindowMove {
                request: tailnet_desk_protocol::WindowMoveRequest {
                    request_id: 17,
                    epoch: 0,
                    operation: tailnet_desk_protocol::WindowMoveOperation::Inspect { source_id: 0 },
                },
            },
            offer,
            pick,
            reveal,
            copy,
            drop_file,
            WireMessage::AddVirtualMonitor {
                request_id: "add".into(),
                expected_epoch: 0,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
            },
            WireMessage::SetDisplayMode {
                request_id: "mode".into(),
                monitor_id: 1,
                width: 1280,
                height: 720,
                refresh_hz: 60,
            },
            WireMessage::SetHostCurtain {
                request_id: "curtain".into(),
                enabled: true,
            },
            WireMessage::AckState { epoch: 0 },
            WireMessage::SessionControl(ControlCommand::SetViewOnly { view_only: true }),
            WireMessage::Ping { timestamp_ms: 9 },
            WireMessage::SessionControl(ControlCommand::Disconnect {
                reason: "done".into(),
            }),
        ] {
            stream.extend(encode_wire_message(&cmd).unwrap());
        }
        let (_snapshot, snapshot) = watch::channel(layout.clone());
        let (tx, mut replies) = mpsc::channel(16);
        let (ctl, mut commands) = mpsc::channel(2);
        let (vdd, mut requests) = mpsc::channel(2);
        let worker =
            ClipboardWorker::spawn(shared.clone(), snapshot.clone(), mpsc::channel(1).0).unwrap();
        read_session_controls(
            &mut stream.as_slice(),
            shared.clone(),
            ctl,
            input,
            tx,
            snapshot,
            Arc::new(worker),
            vdd,
            super::super::video::CaptureRefresh::for_test(),
        )
        .await
        .unwrap();
        assert!(matches!(
            commands.try_recv(),
            Ok(CaptureCommand {
                command: ControlCommand::SetViewOnly { view_only: true },
                ..
            })
        ));
        assert!(commands.is_empty() && requests.try_recv().is_err());
        assert!(
            shared.refusals.take() == Some(clipboard_answer::message(clipboard_answer::REFUSED)),
            "a clipboard request is refused, not ignored"
        );
        assert!(matches!(
            replies.try_recv(),
            Ok(WireMessage::Error {
                code: ErrorCode::Unauthorized,
                message,
            }) if message == "SAS unavailable for this session"
        ));
        assert_eq!(
            replies.try_recv(),
            Ok(WireMessage::WindowMoveResult {
                result: tailnet_desk_protocol::WindowMoveResult::new(
                    17,
                    tailnet_desk_protocol::WindowMoveCode::Forbidden,
                ),
            })
        );
        for (_, expected) in file_denials() {
            assert_eq!(replies.try_recv().unwrap(), expected);
        }
        assert!(
            matches!(replies.try_recv(),Ok(WireMessage::DisplayModeResult{ok:false,code:Some(c),..}) if c=="privacyPaused")
        );
        assert!(
            matches!(replies.try_recv(),Ok(WireMessage::HostCurtainState{active:false,reason:Some(c),..}) if c=="privacyPaused")
        );
        assert!(matches!(
            replies.try_recv(),
            Ok(WireMessage::Pong { timestamp_ms: 9 })
        ));
        assert!(replies.is_empty());
        assert!(shared.is_view_only() && shared.privacy.paused());
        shared.privacy.set(false);
        assert!(matches!(
            shared.privacy_message(&layout),
            Some(WireMessage::DesktopStateChanged {
                desktop: DesktopKind::Default,
                controllable: true,
                ..
            })
        ));
        assert!(!shared.allows_clipboard_send(old));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The shortcut on this PC, while the request still waits for a thread to carry it out.
    #[test]
    fn a_request_to_cover_received_before_the_shortcut_does_not_cover_again() {
        // Other desktops refuse the request anyway.
        if query_active_input_desktop().ok() != Some(DesktopKind::Default) {
            return;
        }
        let (mut shared, dir) = clipboard_fixture();
        shared
            .extensions
            .push(super::super::EXT_HOST_CURTAIN.into());
        // This cover never opens a window: it is refused as soon as it is tried.
        let tried = Arc::new(AtomicBool::new(false));
        let seen = tried.clone();
        shared.curtain = Arc::new(super::super::display::CurtainControl::new(
            tailnet_desk_capture::HostPrivacyCurtain::with_desktop_check(move || {
                seen.store(true, Ordering::Release);
                false
            }),
        ));
        shared.curtain.set_allowed(true);
        shared.temporary_vdd.lock().unwrap().display.curtain = shared.curtain.clone();
        let shared = Arc::new(shared);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let answers = runtime.block_on(async {
            let request = |id: &str| {
                encode_wire_message(&WireMessage::SetHostCurtain {
                    request_id: id.into(),
                    enabled: true,
                })
                .unwrap()
            };
            let (mut viewer, mut host) = tokio::io::duplex(1024);
            viewer.write_all(&request("before")).await.unwrap();
            let (_layouts, snapshot) =
                watch::channel(Arc::new(SessionSnapshot::initial(sample_monitors(), false)));
            let input = InputActor::spawn(false, shared.scope_held.clone(), shared.privacy.clone())
                .unwrap();
            let clipboard =
                ClipboardWorker::spawn(shared.clone(), snapshot.clone(), mpsc::channel(1).0)
                    .unwrap();
            let (tx, mut replies) = mpsc::channel(4);
            // The only thread for such work is busy, so the first request has to wait.
            let (go_on, busy) = std::sync::mpsc::channel::<()>();
            let work = tokio::task::spawn_blocking(move || busy.recv());
            let reading = read_session_controls(
                &mut host,
                shared.clone(),
                mpsc::channel(1).0,
                input,
                tx,
                snapshot,
                Arc::new(clipboard),
                mpsc::channel(1).0,
                super::super::video::CaptureRefresh::for_test(),
            );
            tokio::pin!(reading);
            tokio::select! {
                biased;
                _ = &mut reading => panic!("did not wait for a thread"),
                _ = std::future::ready(()) => {}
            }
            shared.curtain.disable("localEscape");
            viewer.write_all(&request("after")).await.unwrap();
            drop(viewer);
            drop(go_on);
            let _ = work.await.unwrap();
            // The viewer is gone, which ends the loop.
            let _ = reading.await;
            [replies.recv().await, replies.recv().await].map(|answer| match answer {
                Some(WireMessage::HostCurtainState { reason, .. }) => reason,
                other => panic!("unexpected {other:?}"),
            })
        });
        // The second one was sent only after that. This cover is refused by its own check.
        let reasons = ["localEscape", "secureDesktop"].map(|r| Some(r.to_owned()));
        assert_eq!(answers, reasons);
        assert!(tried.load(Ordering::Acquire));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The shortcut on this PC, while the loop that has read the request waits for a lock.
    #[test]
    fn a_request_to_cover_counts_from_the_moment_it_was_read() {
        // Other desktops refuse the request anyway.
        if query_active_input_desktop().ok() != Some(DesktopKind::Default) {
            return;
        }
        let (mut shared, dir) = clipboard_fixture();
        shared
            .extensions
            .push(super::super::EXT_HOST_CURTAIN.into());
        // This cover never opens a window: it is refused as soon as it is tried.
        shared.curtain = Arc::new(super::super::display::CurtainControl::new(
            tailnet_desk_capture::HostPrivacyCurtain::with_desktop_check(|| false),
        ));
        shared.curtain.set_allowed(true);
        shared.temporary_vdd.lock().unwrap().display.curtain = shared.curtain.clone();
        let shared = Arc::new(shared);
        let runtime = || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
        };
        let request = |id: &str| {
            encode_wire_message(&WireMessage::SetHostCurtain {
                request_id: id.into(),
                enabled: true,
            })
            .unwrap()
        };
        let (first, second) = (request("first1"), request("second"));
        assert_eq!(first.len(), second.len());
        // There is room for one of them, so the second fits once the first was read.
        let (mut viewer, mut host) = tokio::io::duplex(first.len());
        let (tx, mut replies) = mpsc::channel(4);
        let busy = shared.refusals.busy();
        let answers = std::thread::scope(|scope| {
            scope.spawn(|| {
                runtime().block_on(async {
                    let (_layouts, snapshot) = watch::channel(Arc::new(SessionSnapshot::initial(
                        sample_monitors(),
                        false,
                    )));
                    let input =
                        InputActor::spawn(false, shared.scope_held.clone(), shared.privacy.clone())
                            .unwrap();
                    let clipboard = ClipboardWorker::spawn(
                        shared.clone(),
                        snapshot.clone(),
                        mpsc::channel(1).0,
                    )
                    .unwrap();
                    // The viewer leaves in the end, which ends the loop.
                    let _ = read_session_controls(
                        &mut host,
                        shared.clone(),
                        mpsc::channel(1).0,
                        input,
                        tx,
                        snapshot,
                        Arc::new(clipboard),
                        mpsc::channel(1).0,
                        super::super::video::CaptureRefresh::for_test(),
                    )
                    .await;
                });
            });
            runtime().block_on(async {
                viewer.write_all(&first).await.unwrap();
                let read = timeout(Duration::from_secs(5), viewer.write_all(&second)).await;
                // The loop takes the number right after the last byte.
                tokio::time::sleep(Duration::from_millis(200)).await;
                shared.curtain.disable("localEscape");
                drop(busy);
                assert!(read.is_ok(), "the first request was not read");
                let answers = [replies.recv().await, replies.recv().await];
                drop(viewer);
                answers.map(|answer| match answer {
                    Some(WireMessage::HostCurtainState { reason, .. }) => reason,
                    other => panic!("unexpected {other:?}"),
                })
            })
        });
        // The second one was read only after that. This cover is refused by its own check.
        let reasons = ["localEscape", "secureDesktop"].map(|r| Some(r.to_owned()));
        assert_eq!(answers, reasons);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_lost_connection_cancels_a_request_to_cover_at_once() {
        let (shared, dir) = clipboard_fixture();
        let received = shared.curtain.asked();
        // Whatever comes later has to wait.
        let busy = shared.inner.lock().unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| drop(SessionGuard(&shared)));
            let end = std::time::Instant::now() + Duration::from_secs(5);
            while shared.curtain.asked() == received {
                assert!(std::time::Instant::now() < end, "not cancelled yet");
                std::thread::sleep(Duration::from_millis(1));
            }
            drop(busy);
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn clipboard_initial_ack_survives_a_poll_binding_across_grants() {
        let (shared, dir) = clipboard_fixture_with_desktop_state(true, true);
        let change = |epoch, desktop, held| {
            shared.apply_transition(epoch, desktop, false, held, true, Default::default());
        };
        change(1, DesktopKind::Default, false);
        shared.ack_epoch_with(1, DesktopKind::Default, false, || 10);
        let stale = shared.clipboard_watch_epoch().unwrap();

        // The poll resumes binding only after the next grant has its own baseline.
        change(2, DesktopKind::Winlogon, true);
        change(3, DesktopKind::Default, false);
        shared.ack_epoch_with(3, DesktopKind::Default, false, || 20);
        let current = shared.clipboard_watch_epoch().unwrap();
        assert_eq!(shared.take_clipboard_baseline(stale), None);
        assert_eq!(shared.take_clipboard_baseline(current), Some(20));
        assert_eq!(shared.take_clipboard_baseline(current), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_new_screen_layout_does_not_stop_file_transfers() {
        let (shared, dir) = clipboard_fixture();
        let change = |epoch, desktop, held| {
            shared.apply_transition(epoch, desktop, false, held, true, Default::default());
        };
        let ack = |epoch| shared.ack_epoch(epoch, DesktopKind::Default, false);
        change(1, DesktopKind::Default, false);
        assert!(shared.files_held(), "the first layout is not known yet");
        ack(1);
        let transfer = shared
            .file_registry()
            .register(
                &shared.session_id,
                &shared.peer,
                "file".into(),
                Zeroizing::new("a".repeat(64)),
            )
            .ok()
            .unwrap();
        for epoch in [2, 3] {
            change(epoch, DesktopKind::Default, false);
            assert!(shared.is_held() && !shared.files_held());
        }
        ack(3);
        assert!(!shared.is_held() && !*transfer.cancel_rx.borrow());
        // The secure desktop does, and a layout change before the answer changes nothing.
        change(4, DesktopKind::Winlogon, true);
        assert!(*transfer.cancel_rx.borrow());
        change(5, DesktopKind::Default, false);
        change(6, DesktopKind::Default, false);
        assert!(shared.files_held());
        ack(6);
        assert!(!shared.files_held());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn mode_changes_survive_default_layout_barriers_but_not_desktop_loss() {
        use WireMessage::*;
        let (shared, dir, _console) = control_fixture();
        let layout = SessionSnapshot::initial(sample_monitors(), false);
        let monitor_id = layout.monitors[0].id;
        let wake = super::super::video::CaptureRefresh::for_test();
        let (tx, _rx) = mpsc::channel(2);
        {
            let mut session = shared.temporary_vdd.lock().unwrap();
            session.display.mock_modes();
            session.display.set_allowed(true);
        }
        let run = |cmd| {
            let received = shared.curtain.asked();
            shared.display_command(cmd, &layout, DesktopKind::Default, 0, received, &wake, &tx)
        };
        let transition = |epoch, desktop| {
            shared.apply_transition(
                epoch,
                desktop,
                false,
                false,
                true,
                VddPermissions::default(),
            )
        };
        let list = ListDisplayModes {
            request_id: "list".into(),
            monitor_id,
        };
        let set = SetDisplayMode {
            request_id: "r".into(),
            monitor_id,
            width: 1280,
            height: 720,
            refresh_hz: 60,
        };
        let confirm = ConfirmDisplayMode {
            request_id: "r".into(),
            monitor_id,
        };
        let revert = RevertDisplayMode {
            request_id: "r".into(),
            monitor_id,
            restore_original: false,
        };
        let curtain = SetHostCurtain {
            request_id: "c".into(),
            enabled: false,
        };
        assert!(matches!(
            run(set.clone()),
            DisplayModeResult {
                ok: true,
                pending_confirm: true,
                ..
            }
        ));
        transition(1, DesktopKind::Default);
        assert!(shared.is_held());
        assert!(matches!(
            run(confirm.clone()),
            DisplayModeResult {
                ok: true,
                pending_confirm: false,
                ..
            }
        ));
        assert!(
            matches!(run(list.clone()), DisplayModes { ok: true, current: Some(mode), .. } if mode.width == 1280)
        );
        assert!(matches!(
            run(curtain.clone()),
            HostCurtainState { reason: None, .. }
        ));
        assert!(shared.set_view_only(true));
        assert!(matches!(run(list.clone()), DisplayModes { ok: true, .. }));
        // A layout barrier preserves existing control but cannot grant new control.
        assert!(!shared.set_view_only(false));
        assert!(shared.is_view_only());
        shared.ack_epoch(1, DesktopKind::Default, false);
        assert!(shared.set_view_only(false));
        transition(2, DesktopKind::Default);
        assert!(shared.is_held());
        let next = SetDisplayMode {
            request_id: "r".into(),
            monitor_id,
            width: 1440,
            height: 720,
            refresh_hz: 60,
        };
        assert!(matches!(
            run(next),
            DisplayModeResult {
                ok: true,
                pending_confirm: true,
                ..
            }
        ));
        transition(3, DesktopKind::Default);
        assert!(
            matches!(run(revert.clone()), DisplayModeResult { ok: true, reverted: true, current: Some(mode), .. } if mode.width == 1280)
        );
        let assert_blocked = || {
            for cmd in [&list, &set, &confirm, &revert, &curtain] {
                assert!(matches!(run(cmd.clone()),
                    DisplayModes { ok: false, code: Some(c), .. }
                    | DisplayModeResult { ok: false, code: Some(c), .. }
                    | HostCurtainState { reason: Some(c), .. } if c == "secureDesktop"));
            }
        };
        for (epoch, desktop) in [
            (4, DesktopKind::Winlogon),
            (5, DesktopKind::ScreenSaver),
            (6, DesktopKind::Unknown),
        ] {
            transition(epoch, desktop);
            assert_blocked();
        }
        transition(7, DesktopKind::Default);
        shared.scope_held.store(true, Ordering::Release);
        assert_blocked();
        shared.scope_held.store(false, Ordering::Release);
        shared.temporary_vdd.lock().unwrap().closed = true;
        assert_blocked();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn display_mode_denials_precede_driver_calls_for_set_and_revert() {
        let (shared, dir, _console) = control_fixture();
        let mut layout = SessionSnapshot::initial(vec![], false);
        let wake = super::super::video::CaptureRefresh::for_test();
        for (view, live, desktop, paused, reason) in [
            (
                false,
                DesktopKind::Default,
                DesktopKind::Default,
                false,
                "unknownMonitor",
            ),
            (
                true,
                DesktopKind::Default,
                DesktopKind::Default,
                false,
                "viewOnly",
            ),
            (
                false,
                DesktopKind::Winlogon,
                DesktopKind::Default,
                false,
                "secureDesktop",
            ),
            (
                false,
                DesktopKind::Default,
                DesktopKind::Winlogon,
                false,
                "secureDesktop",
            ),
            (
                false,
                DesktopKind::Default,
                DesktopKind::Default,
                true,
                "privacyPaused",
            ),
        ] {
            layout.desktop = desktop;
            shared.privacy.set(paused);
            shared.set_view_only(view);
            for cmd in [
                WireMessage::SetDisplayMode {
                    request_id: "set".into(),
                    monitor_id: 42,
                    width: 1280,
                    height: 720,
                    refresh_hz: 60,
                },
                WireMessage::RevertDisplayMode {
                    request_id: "revert".into(),
                    monitor_id: 42,
                    restore_original: true,
                },
                WireMessage::ConfirmDisplayMode {
                    request_id: "confirm".into(),
                    monitor_id: 42,
                },
            ] {
                let reply = shared.display_command(
                    cmd,
                    &layout,
                    live,
                    shared.privacy.generation(),
                    0,
                    &wake,
                    &mpsc::channel(1).0,
                );
                assert!(
                    matches!(reply,WireMessage::DisplayModeResult{code:Some(c),ok:false,pending_confirm:false,confirm_secs:0,..} if c==reason)
                );
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(start_paused = true)]
    async fn pending_paste_cannot_cross_a_pause_and_view_only_downgrade() {
        let (mut session, dir, _console) = control_fixture();
        session.extensions.push(EXT_DESKTOP_STATE.into());
        let shared = Arc::new(session);
        let (worker, _jobs) = super::super::clipboard::HeldJobs::worker(&shared);
        let commits = worker.commits().clone();
        let (layout, snapshot) =
            watch::channel(Arc::new(SessionSnapshot::initial(sample_monitors(), false)));
        let (tx, mut jobs) = mpsc::channel(4);
        let (ctl, mut commands) = mpsc::channel(2);
        let (responses, mut replies) = mpsc::channel(2);
        let (mut viewer, mut reader) = tokio::io::duplex(4096);
        let keys = PasteKeys::default();
        let read = read_session_controls(
            &mut reader,
            shared.clone(),
            ctl,
            InputActor {
                tx,
                allow_uac: Arc::default(),
                paste_keys: keys.clone(),
            },
            responses,
            snapshot,
            Arc::new(worker),
            mpsc::channel(1).0,
            super::super::video::CaptureRefresh::for_test(),
        );
        tokio::pin!(read);
        let mut send = async |message| {
            let frame = encode_wire_message(&message).unwrap();
            viewer.write_all(&frame).await.unwrap();
        };
        let key = |scancode, pressed| InputEvent::Key {
            scancode,
            extended: false,
            pressed,
            virtual_key: None,
        };
        let tick = Duration::from_millis(1);
        send(WireMessage::Input(key(0x1d, true))).await;
        assert!(timeout(tick, &mut read).await.is_err());
        let InputJob::Inject {
            event,
            snapshot,
            bounds,
            reply,
        } = jobs.try_recv().unwrap()
        else {
            panic!("expected Ctrl down");
        };
        assert_eq!(event, key(0x1d, true));
        let mut keyboard = tailnet_desk_input::MockInputInjector::new();
        keyboard
            .inject(&event, &snapshot.monitors, &bounds)
            .unwrap();
        keys.tried(&event, true);
        reply.send(Ok(())).unwrap();

        let mut commit = commits.begin();
        let restrict = ControlCommand::SetViewOnly { view_only: true };
        send(WireMessage::Input(key(0x2f, true))).await;
        send(WireMessage::SessionControl(restrict.clone())).await;
        send(WireMessage::Input(key(0x1e, true))).await;
        assert!(timeout(tick, &mut read).await.is_err());
        assert!(jobs.is_empty() && commands.is_empty());
        shared.privacy.set(true);
        shared.privacy.set(false);
        commit.written();
        drop(commit);
        assert!(timeout(tick, &mut read).await.is_err());
        let InputJob::ReleaseAll { reply } = jobs.try_recv().unwrap() else {
            panic!("pending input reached the actor before release");
        };
        assert!(commands.is_empty());
        let released = keyboard.release_all_stuck_keys().unwrap();
        assert_eq!(keyboard.events, [key(0x1d, true), key(0x1d, false)]);
        keys.released();
        reply.send(Ok(released)).unwrap();
        assert!(timeout(tick, &mut read).await.is_err());
        assert_eq!(commands.try_recv().unwrap().command, restrict);
        assert!(shared.is_view_only() && jobs.is_empty());

        // Only the current ACK may reopen the layout. Neither may restore control.
        shared.apply_transition(
            1,
            DesktopKind::Default,
            false,
            false,
            true,
            VddPermissions::default(),
        );
        let mut next = SessionSnapshot::initial(sample_monitors(), false);
        next.epoch = 1;
        layout.send_replace(Arc::new(next));
        for epoch in [0, 1] {
            send(WireMessage::AckState { epoch }).await;
            send(WireMessage::Input(key(0x1e, true))).await;
            send(WireMessage::Ping {
                timestamp_ms: epoch,
            })
            .await;
            assert!(timeout(tick, &mut read).await.is_err());
            assert_eq!(
                replies.try_recv().unwrap(),
                WireMessage::Pong {
                    timestamp_ms: epoch
                }
            );
            assert_eq!(shared.is_held(), epoch == 0);
            assert!(shared.is_view_only() && jobs.is_empty());
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn pre_downgrade_ticket_can_resume_only_as_viewer() {
        for view_only in [false, true] {
            let (shared, dir, _console) = control_fixture();
            let state = &shared.worker_state;
            let token = state
                .issue_resume_ticket(
                    &shared.session_id,
                    &shared.peer,
                    0,
                    false,
                    shared.extensions.clone(),
                    vec![],
                    shared.codec.resume_handle(),
                    &[],
                    shared.temporary_vdd.clone(),
                    Default::default(),
                )
                .unwrap();
            assert!(shared.set_view_only(true));
            let slot = state
                .enter_resume_grace_with_desktop(
                    &shared.session_id,
                    DesktopKind::Default,
                    Instant::now(),
                )
                .unwrap();
            assert_eq!(state.resume_view(&slot), (true, false));
            let (accepted, ..) = state
                .consume_resume_ticket(
                    &slot,
                    &shared.peer,
                    view_only,
                    &shared.extensions,
                    &[],
                    &[],
                    (DesktopKind::Default, None),
                    Some(&token),
                    false,
                )
                .unwrap();
            assert_eq!(accepted, view_only);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn scope_hold_stops_queued_input_and_stale_ack_cannot_resume_io() {
        let (shared, dir) = clipboard_fixture();
        let input =
            InputActor::spawn(false, shared.scope_held.clone(), shared.privacy.clone()).unwrap();
        let old = Arc::new(SessionSnapshot::initial(sample_monitors(), false));
        let bounds = VirtualDesktopBounds::from_monitors(&old.monitors).unwrap();
        shared.scope_held.store(true, Ordering::Release);
        assert!(shared.is_held());
        assert!(!shared.allows_clipboard_receive(0));
        assert!(!shared.allows_clipboard_send(0));
        assert_eq!(
            input.inject(InputEvent::ReleaseAllKeys, &old, bounds).await,
            Err("Input layout changed".into()),
        );
        shared.apply_transition(
            1,
            DesktopKind::Default,
            false,
            false,
            true,
            VddPermissions::default(),
        );
        shared.ack_epoch(1, DesktopKind::Default, false);
        shared.scope_held.store(false, Ordering::Release);
        assert!(shared.is_held());
        shared.ack_epoch(1, DesktopKind::Default, false);
        assert!(!shared.is_held());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn only_one_exiting_input_thread_drains_and_new_releases_extend_its_deadline() {
        fn pending() -> PendingReleaseQueue {
            let queue = PendingReleaseQueue::new();
            let mut held = tailnet_desk_input::ModifierTracker::new();
            held.record_key(0x2a, false, true);
            assert_eq!(held.drain_into_queue(&queue), 1);
            queue
        }

        let mut kept = StrandedReleases::new();
        kept.keep(pending());
        // The desktop stayed locked past the deadline set by SetEpoch.
        let original = Instant::now() - Duration::from_secs(1);
        kept.deadline = Some(original);
        let earliest_deadline = Instant::now() + STRANDED_LINGER;
        let kept = Mutex::new(kept);
        let start = std::sync::Barrier::new(3);
        let (tx, rx) = std::sync::mpsc::channel();
        let retry = Mutex::new(());
        thread::scope(|scope| {
            let paused = retry.lock().unwrap();
            for _ in 0..3 {
                scope.spawn(|| {
                    start.wait();
                    let drain = kept
                        .lock()
                        .unwrap()
                        .claim_on_exit([PendingReleaseQueue::new(), PendingReleaseQueue::new()]);
                    tx.send(drain).unwrap();
                    if drain {
                        let _permit = retry.lock().unwrap();
                        let mut state = kept.lock().unwrap();
                        assert!(state.continue_draining(original));
                        assert_eq!(state.queues.len(), 2);
                        assert!(state.retry(|| true, |q| q.clear_for_new_session()));
                        assert!(!state.continue_draining(original));
                    }
                });
            }
            let owners = (0..3)
                .filter(|_| rx.recv_timeout(Duration::from_secs(3)).unwrap())
                .count();
            assert_eq!(owners, 1);
            {
                let mut state = kept.lock().unwrap();
                assert!(state.deadline.unwrap() >= earliest_deadline);
                state.deadline = Some(original);
                assert!(!state.claim_on_exit([pending(), PendingReleaseQueue::new()]));
                assert!(state.deadline.unwrap() >= earliest_deadline);
            }
            drop(paused);
        });
        let mut state = kept.lock().unwrap();
        assert!(!state.drainer_active);
        assert!(state.claim_on_exit([pending(), PendingReleaseQueue::new()]));
        let deadline = state.deadline.unwrap();
        assert!(!state.continue_draining(deadline));
        assert!(!state.drainer_active);
        assert_eq!(state.queues.len(), 1);
    }

    #[test]
    fn drainer_guard_releases_only_on_panic_and_preserves_a_successor() {
        let kept = Mutex::new(StrandedReleases::new());
        let guard = DrainerGuard(&kept);
        // A successor took over between continue_draining and normal guard drop.
        kept.lock().unwrap().drainer_active = true;
        drop(guard);
        assert!(kept.lock().unwrap().drainer_active);

        let result = std::panic::catch_unwind(|| {
            let _guard = DrainerGuard(&kept);
            let _state = kept.lock().unwrap();
            panic!("failed while retrying releases");
        });
        assert!(result.is_err());
        let state = kept.lock().unwrap_or_else(|e| e.into_inner());
        assert!(!state.drainer_active);
    }

    #[test]
    fn keys_held_across_a_uac_prompt_are_released_when_the_desktop_returns() {
        let mut kept = StrandedReleases::new();
        let mut queue = PendingReleaseQueue::new();
        // An empty queue simply moves on.
        assert!(!advance_release_queue(&mut queue, 0, &mut kept));
        let mut held = tailnet_desk_input::ModifierTracker::new();
        held.record_key(0x2a, false, true);
        assert_eq!(held.drain_into_queue(&queue), 1);

        // The UAC prompt takes the desktop before the key-up is accepted.
        assert!(advance_release_queue(&mut queue, 1, &mut kept));
        assert!(queue.is_empty());
        assert!(kept.retry(|| false, |_| panic!("sent to the secure desktop")));
        assert!(!advance_release_queue(&mut queue, 2, &mut kept));
        assert_eq!(kept.queues.len(), 1);
        assert_eq!(kept.queues[0].len(), 1);

        // A key-up Windows still refuses blocks new input and stays queued.
        assert!(!kept.retry(|| true, |_| {}));
        assert_eq!(kept.queues.len(), 1);

        let mut sent = 0;
        assert!(kept.retry(
            || true,
            |queue| {
                sent += queue.len();
                queue.clear_for_new_session();
            }
        ));
        assert_eq!(sent, 1);
        assert!(kept.queues.is_empty());
        assert!(kept.retry(|| panic!("nothing left"), |_| {}));
    }

    #[test]
    fn a_refused_key_up_is_retried_without_another_input() {
        let (tx, mut rx) = mpsc::channel(1);
        let queue = PendingReleaseQueue::new();
        let mut held = tailnet_desk_input::ModifierTracker::new();
        held.record_key(0x1d, false, true);
        assert_eq!(held.drain_into_queue(&queue), 1);

        // Nothing arrives, yet the thread wakes to try the key-up again.
        let retry_at = &mut None;
        for _ in 0..2 {
            assert!(matches!(
                next_input_job(&mut rx, !queue.is_empty(), retry_at),
                Some(InputJob::RetryReleases)
            ));
        }
        // A real job still wakes it at once.
        let sender = thread::spawn(move || {
            tx.blocking_send(InputJob::ReleaseAll {
                reply: oneshot::channel().0,
            })
            .unwrap();
            tx
        });
        let job = loop {
            match next_input_job(&mut rx, true, retry_at) {
                Some(InputJob::RetryReleases) => {}
                job => break job,
            }
        };
        assert!(matches!(job, Some(InputJob::ReleaseAll { .. })));
        drop(sender.join().unwrap());
        while next_input_job(&mut rx, true, retry_at).is_some() {}
        assert!(next_input_job(&mut rx, false, retry_at).is_none());
        assert!(retry_at.is_none(), "the next failure gets its full time");
    }

    /// Moves to a hidden monitor come faster than the retries, and they release nothing.
    #[test]
    fn other_jobs_do_not_put_off_the_retry_of_a_key_up() {
        let (tx, mut rx) = mpsc::channel(1);
        let retry_at = &mut None;
        let begun = std::time::Instant::now();
        for _ in 0..2 {
            loop {
                let _ = tx.try_send(InputJob::MoveRefused);
                match next_input_job(&mut rx, true, retry_at) {
                    Some(InputJob::MoveRefused) => thread::sleep(Duration::from_millis(1)),
                    Some(InputJob::RetryReleases) => break,
                    _ => panic!("unexpected job"),
                }
                assert!(begun.elapsed() < Duration::from_secs(10), "never retried");
            }
        }
        assert!(begun.elapsed() >= RELEASE_RETRY * 2);
    }

    #[tokio::test]
    async fn releaser_waits_briefly_and_does_not_keep_the_input_thread() {
        let (tx, mut rx) = mpsc::channel(1);
        let input = InputActor {
            tx,
            allow_uac: Arc::default(),
            paste_keys: PasteKeys::default(),
        };
        let releaser = input.releaser();
        let worker = thread::spawn(move || {
            let Some(InputJob::ReleaseAll { reply }) = rx.blocking_recv() else {
                panic!()
            };
            reply.send(Ok(1)).unwrap();
            // Only the actor's own sender keeps this open.
            assert!(rx.blocking_recv().is_none());
        });
        let started = std::time::Instant::now();
        releaser.release_within(Duration::from_secs(20));
        assert!(started.elapsed() < Duration::from_secs(10));
        let late = input.releaser();
        drop(input);
        worker.join().unwrap();
        late.release_within(Duration::from_secs(20));
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[tokio::test]
    async fn held_transition_rejects_input_from_the_previous_epoch() {
        for desktop in [
            DesktopKind::ScreenSaver,
            DesktopKind::Unknown,
            DesktopKind::Winlogon,
        ] {
            let input = InputActor::spawn(false, Arc::default(), Arc::default()).unwrap();
            let old = Arc::new(SessionSnapshot::initial(sample_monitors(), false));
            let bounds = VirtualDesktopBounds::from_monitors(&old.monitors).unwrap();
            let (snapshot, current) = watch::channel(old.clone());
            let plan = plan_desktop_transition(
                &old,
                desktop,
                false,
                sample_monitors(),
                None,
                false,
                false,
                true,
                true,
            )
            .unwrap();
            assert!(plan.held);
            plan.prepare_input(&input, &snapshot).await;
            assert_eq!(current.borrow().epoch, plan.next.epoch);

            // Submit a delayed job without generating a native key or pointer event.
            assert_eq!(
                input.inject(InputEvent::ReleaseAllKeys, &old, bounds).await,
                Err("Input layout changed".into()),
                "{desktop:?}"
            );
        }
    }

    /// Without a native key event.
    #[tokio::test]
    async fn the_paste_check_knows_only_keys_that_the_input_thread_left_down() {
        let input = InputActor::spawn(false, Arc::default(), Arc::default()).unwrap();
        let layout = Arc::new(SessionSnapshot::initial(sample_monitors(), false));
        let bounds = VirtualDesktopBounds::from_monitors(&layout.monitors).unwrap();
        assert!(input.set_epoch(layout.epoch + 1).await);
        let key = |scancode, pressed| InputEvent::Key {
            scancode,
            extended: false,
            pressed,
            virtual_key: None,
        };
        let (ctrl, alt, v) = (0x1d, 0x38, key(0x2f, true));
        let keys = input.paste_keys.clone();
        keys.tried(&key(ctrl, true), true);
        assert!(keys.pastes(&v));
        // It is from the layout before.
        let refused = Err("Input layout changed".to_owned());
        let result = input.inject(key(alt, true), &layout, bounds).await;
        assert_eq!(result, refused);
        assert!(keys.pastes(&v), "Alt did not get here");
        keys.tried(&key(alt, true), true);
        let result = input.inject(key(alt, false), &layout, bounds).await;
        assert_eq!(result, refused);
        assert!(keys.pastes(&v), "a release always counts");

        for way in ["all", "epoch", "policy"] {
            keys.tried(&key(alt, true), true);
            match way {
                "all" => drop(input.release_all().await.unwrap()),
                "epoch" => assert!(input.set_epoch(layout.epoch + 2).await),
                _ => {
                    input.update_policy(true);
                    let wheel = InputEvent::MouseWheel {
                        delta_x: 0,
                        delta_y: 0,
                    };
                    assert_eq!(input.inject(wheel, &layout, bounds).await, refused);
                }
            }
            keys.tried(&key(ctrl, true), true);
            assert!(keys.pastes(&v), "{way}");
        }
    }

    #[tokio::test]
    async fn input_for_a_desktop_that_is_gone_never_reaches_the_next_one() {
        let click = |pressed| InputEvent::MouseButton {
            button: MouseButtonKind::Left,
            pressed,
            suppress_edge_snap: false,
        };
        let key = |pressed| InputEvent::Key {
            scancode: 0x1e,
            extended: false,
            pressed,
            virtual_key: None,
        };
        let (normal, secure) = (DesktopKind::Default, DesktopKind::Winlogon);
        for (seen, live) in [(secure, normal), (normal, secure)] {
            for event in [click(true), key(true)] {
                assert!(meant_for_another_desktop(&event, seen, || live));
                assert!(!meant_for_another_desktop(&event, seen, || seen));
            }
            for event in [click(false), key(false), InputEvent::ReleaseAllKeys] {
                assert!(!meant_for_another_desktop(&event, seen, || live));
            }
        }

        // The input thread asks before it sends. No test runs on a screen saver, and a wheel
        // that does not turn would do nothing if it did get through.
        let input = InputActor::spawn(true, Arc::default(), Arc::default()).unwrap();
        let mut seen = SessionSnapshot::initial(sample_monitors(), true);
        seen.desktop = DesktopKind::ScreenSaver;
        let bounds = VirtualDesktopBounds::from_monitors(&seen.monitors).unwrap();
        let still = InputEvent::MouseWheel {
            delta_x: 0,
            delta_y: 0,
        };
        assert_eq!(
            input.inject(still, &Arc::new(seen), bounds).await,
            Err("Input layout changed".into())
        );
    }

    #[tokio::test]
    async fn input_policy_bypasses_backpressure_and_replies_do_not_block() {
        let (tx, mut rx) = mpsc::channel(1);
        let input = InputActor {
            tx,
            allow_uac: Arc::new(AtomicBool::new(true)),
            paste_keys: PasteKeys::default(),
        };
        let snapshot = Arc::new(SessionSnapshot::initial(sample_monitors(), true));
        let bounds = VirtualDesktopBounds::from_monitors(&snapshot.monitors).unwrap();
        let (_, ()) = tokio::join!(
            async {
                input
                    .inject(InputEvent::ReleaseAllKeys, &snapshot, bounds)
                    .await
                    .unwrap();
                assert_eq!(input.release_all().await.unwrap(), 2);
                assert!(input.set_epoch(8).await);
            },
            async {
                assert_eq!(input.tx.capacity(), 0);
                input.update_policy(false);
                assert!(!input.allow_uac.load(Ordering::Acquire));
                let Some(InputJob::Inject {
                    snapshot: shared,
                    reply,
                    ..
                }) = rx.recv().await
                else {
                    panic!()
                };
                assert!(Arc::ptr_eq(&shared, &snapshot));
                reply.send(Ok(())).unwrap();
                let Some(InputJob::ReleaseAll { reply }) = rx.recv().await else {
                    panic!()
                };
                reply.send(Ok(2)).unwrap();
                let Some(InputJob::SetEpoch { epoch: 8, reply }) = rx.recv().await else {
                    panic!()
                };
                reply.send(true).unwrap();
            }
        );
    }

    #[tokio::test]
    async fn full_capture_queue_waits_without_losing_monitor_changes() {
        let (tx, mut rx) = mpsc::channel(1);
        let refresh = super::super::video::CaptureRefresh::for_test();
        let asked = AskedAt::default();
        let command = ControlCommand::RequestKeyframe;
        assert!(tx.try_send(CaptureCommand { command, asked }).is_ok());
        let (result, ()) = tokio::join!(
            capture_control(
                &tx,
                &refresh,
                ControlCommand::SelectMonitor { monitor_id: 4 },
                asked,
            ),
            async {
                assert!(matches!(
                    rx.recv().await.map(|c| c.command),
                    Some(ControlCommand::RequestKeyframe)
                ));
                assert!(matches!(
                    rx.recv().await.map(|c| c.command),
                    Some(ControlCommand::SelectMonitor { monitor_id: 4 })
                ));
            }
        );
        result.unwrap();
    }

    fn sample_monitors() -> Vec<MonitorInfo> {
        vec![MonitorInfo {
            id: 1,
            name: r"\\.\DISPLAY1".into(),
            width: 1920,
            height: 1080,
            origin_x: 0,
            origin_y: 0,
            dpi_scale_percent: 100,
            is_primary: true,
            is_virtual: false,
        }]
    }

    #[test]
    fn winlogon_transition_is_controllable_when_uac_policy_enabled() {
        let monitors = sample_monitors();
        let initial = SessionSnapshot::initial(monitors.clone(), true);
        let plan = plan_desktop_transition(
            &initial,
            DesktopKind::Winlogon,
            true,
            monitors,
            None,
            true,
            false,
            true,
            true,
        )
        .unwrap();
        assert!(!plan.held);
        assert_eq!(plan.next.epoch, 1);
        assert_eq!(plan.next.desktop, DesktopKind::Winlogon);
        assert!(matches!(
            plan.messages.first(),
            Some(WireMessage::DesktopStateChanged {
                epoch: 1,
                desktop: DesktopKind::Winlogon,
                controllable: true,
                uipi_blocked: false,
            })
        ));
        assert!(matches!(
            plan.messages.get(1),
            Some(WireMessage::MonitorLayoutChanged {
                availability: DisplayAvailability::Ready,
                can_add_virtual: false,
                can_remove_virtual: false,
                vdd_unavailable_reason: Some(ref r),
                ..
            }) if r == "policyDisabled"
        ));
        assert!(matches!(
            plan.messages.get(2),
            Some(WireMessage::StateBarrier { epoch: 1 })
        ));
        // Verify protocol codec accepts Winlogon + controllable: true!
        for msg in &plan.messages {
            let encoded = encode_wire_message(msg).unwrap();
            let (decoded, _) = decode_wire_message(&encoded).unwrap();
            assert_eq!(&decoded, msg);
        }
    }

    #[test]
    fn winlogon_transition_holds_when_uac_policy_disabled_and_recovers_on_default() {
        let monitors = sample_monitors();
        let initial = SessionSnapshot::initial(monitors.clone(), false);
        let held_plan = plan_desktop_transition(
            &initial,
            DesktopKind::Winlogon,
            false,
            monitors.clone(),
            None,
            false,
            false,
            true,
            true,
        )
        .unwrap();
        assert!(held_plan.held);
        assert_eq!(held_plan.messages.len(), 1);
        assert!(matches!(
            held_plan.messages[0],
            WireMessage::DesktopStateChanged {
                epoch: 1,
                desktop: DesktopKind::Winlogon,
                controllable: false,
                uipi_blocked: false,
            }
        ));

        // Stability requires two consecutive Default samples after hold.
        let mut stable = DesktopStability::default();
        assert_eq!(
            stable.observe(true, DesktopKind::Winlogon, DesktopKind::Default, false),
            DesktopKind::Winlogon
        );
        assert_eq!(
            stable.observe(true, DesktopKind::Winlogon, DesktopKind::Default, false),
            DesktopKind::Default
        );

        let recovered = plan_desktop_transition(
            &held_plan.next,
            DesktopKind::Default,
            false,
            monitors,
            None,
            false,
            false,
            true,
            true,
        )
        .unwrap();
        assert!(!recovered.held);
        assert!(matches!(
            recovered.messages.first(),
            Some(WireMessage::DesktopStateChanged {
                epoch: 2,
                desktop: DesktopKind::Default,
                controllable: true,
                uipi_blocked: false,
            })
        ));
        assert!(matches!(
            recovered.messages.last(),
            Some(WireMessage::StateBarrier { epoch: 2 })
        ));
    }

    #[test]
    fn vdd_unavailable_reason_reports_all_five_contract_codes() {
        assert_eq!(
            vdd_unavailable_reason("notInstalled", true, true, false, 0),
            Some("notInstalled")
        );
        assert_eq!(
            vdd_unavailable_reason("restartRequired", true, true, false, 0),
            Some("restartRequired")
        );
        assert_eq!(
            vdd_unavailable_reason("enumerationError", true, true, false, 0),
            Some("enumerationError")
        );
        assert_eq!(
            vdd_unavailable_reason("ready", false, true, false, 0),
            Some("policyDisabled")
        );
        assert_eq!(
            vdd_unavailable_reason("ready", true, false, false, 0),
            Some("noFreeSlot")
        );
        assert_eq!(
            vdd_unavailable_reason("ready", true, true, false, 4),
            Some("noFreeSlot")
        );
        assert_eq!(vdd_unavailable_reason("ready", true, true, false, 2), None);
        // A driver that does not answer for a moment is not full.
        assert_eq!(vdd_unavailable_reason("ready", true, false, true, 2), None);
        assert_eq!(
            vdd_unavailable_reason("ready", false, false, true, 2),
            Some("policyDisabled")
        );
        assert_eq!(
            vdd_unavailable_reason("ready", true, false, true, 4),
            Some("noFreeSlot")
        );
    }

    #[test]
    fn a_vdd_that_can_only_be_removed_offers_no_second_one() {
        let mut monitor = sample_monitors()[0].clone();
        (monitor.id, monitor.is_primary) = (7, false);
        let monitors = [monitor];
        for (add, remove) in [(false, true), (true, false), (true, true), (false, false)] {
            let status = serde_json::from_value(serde_json::json!({
                "detected": true, "driverName": null, "displayCount": 2,
                "headlessDetected": false, "driverState": "ready",
                "managedMonitorIds": [7], "canAdd": add, "canRemove": remove,
            }))
            .unwrap();
            let look = |allowed| {
                compute_vdd_permissions(Some(&status), &monitors, allowed, DesktopKind::Default)
            };
            let got = look(true);
            assert_eq!((got.add, got.remove), (add, remove));
            assert_eq!(got.reason, (!add).then_some("noFreeSlot"));
            assert!(!look(false).add && !look(false).remove);
        }
    }

    #[test]
    fn screensaver_and_unknown_are_never_controllable() {
        assert!(is_desktop_controllable(DesktopKind::Default, false));
        assert!(is_desktop_controllable(DesktopKind::Default, true));
        assert!(!is_desktop_controllable(DesktopKind::Winlogon, false));
        assert!(is_desktop_controllable(DesktopKind::Winlogon, true));
        assert!(!is_desktop_controllable(DesktopKind::ScreenSaver, true));
        assert!(!is_desktop_controllable(DesktopKind::Unknown, true));
    }

    #[tokio::test]
    async fn legacy_file_request_is_refused_without_cancelling_a_receive() {
        let (mut session, dir) = clipboard_fixture();
        session
            .extensions
            .extend([EXT_DESKTOP_STATE.into(), EXT_FILE_TRANSFER.into()]);
        let shared = Arc::new(session);
        let id = "transfer1";
        let receive = shared
            .file_registry()
            .register(
                &shared.session_id,
                &shared.peer,
                id.into(),
                Zeroizing::new("x".repeat(64)),
            )
            .unwrap();
        let mut stream = Vec::new();
        for message in [
            WireMessage::FilePullRequest {
                transfer_id: id.into(),
                batch_id: "old".into(),
                item_id: 1,
            },
            WireMessage::FilePullRequest {
                transfer_id: "transfer2".into(),
                batch_id: "old".into(),
                item_id: 2,
            },
            WireMessage::Ping { timestamp_ms: 7 },
            WireMessage::SessionControl(ControlCommand::Disconnect {
                reason: "done".into(),
            }),
        ] {
            stream.extend(encode_wire_message(&message).unwrap());
        }
        let (_, snapshot) = watch::channel(Arc::new(SessionSnapshot::initial(vec![], false)));
        let (tx, mut replies) = mpsc::channel(4);
        let worker =
            ClipboardWorker::spawn(shared.clone(), snapshot.clone(), mpsc::channel(1).0).unwrap();
        read_session_controls(
            &mut stream.as_slice(),
            shared.clone(),
            mpsc::channel(1).0,
            InputActor {
                tx: mpsc::channel(1).0,
                allow_uac: Arc::default(),
                paste_keys: PasteKeys::default(),
            },
            tx,
            snapshot,
            Arc::new(worker),
            mpsc::channel(1).0,
            super::super::video::CaptureRefresh::for_test(),
        )
        .await
        .unwrap();
        assert!(shared.file_registry().has_receive(&shared.session_id, id));
        assert!(!shared.file_registry().has_receive("another-session", id));
        assert!(matches!(
            replies.try_recv(),
            Ok(WireMessage::Error { code: ErrorCode::ProtocolMismatch, message })
                if message == "Pull unavailable"
        ));
        assert!(
            matches!(replies.try_recv(), Ok(WireMessage::FileCancel { transfer_id, reason })
            if transfer_id == "transfer2" && reason == "Pull unavailable")
        );
        assert!(matches!(
            replies.try_recv(),
            Ok(WireMessage::Pong { timestamp_ms: 7 })
        ));
        assert!(replies.is_empty());
        assert!(!*receive.cancel_rx.borrow());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn key_presses_wait_until_the_clipboard_thread_has_committed() {
        use super::super::clipboard::HeldJobs;
        if query_active_input_desktop().ok() != Some(DesktopKind::Default) {
            eprintln!("skipped: the interactive desktop is locked or unavailable");
            return;
        }
        let (session, dir) = clipboard_fixture();
        let shared = Arc::new(session);
        let monitors = sample_monitors();
        let motion = InputEvent::MouseMove {
            monitor_id: monitors[0].id,
            norm_x: 0.5,
            norm_y: 0.5,
        };
        let key = InputEvent::Key {
            scancode: 0x2f,
            extended: false,
            pressed: true,
            virtual_key: None,
        };
        let mut stream = Vec::new();
        for message in [
            WireMessage::ClipboardText {
                text: "payload".into(),
                sequence: 1,
            },
            WireMessage::Input(motion.clone()),
            WireMessage::Ping { timestamp_ms: 5 },
            WireMessage::Input(key.clone()),
            WireMessage::SessionControl(ControlCommand::Disconnect {
                reason: "done".into(),
            }),
        ] {
            stream.extend(encode_wire_message(&message).unwrap());
        }
        let (_layout, snapshot) =
            watch::channel(Arc::new(SessionSnapshot::initial(monitors, false)));
        let (worker, mut jobs) = HeldJobs::worker(&shared);
        let (input, mut injected) = mpsc::channel(4);
        let (responses, mut replies) = mpsc::channel(4);
        let reader = tokio::spawn(async move {
            read_session_controls(
                &mut stream.as_slice(),
                shared,
                mpsc::channel(1).0,
                InputActor {
                    tx: input,
                    allow_uac: Arc::default(),
                    paste_keys: PasteKeys::default(),
                },
                responses,
                snapshot,
                Arc::new(worker),
                mpsc::channel(1).0,
                super::super::video::CaptureRefresh::for_test(),
            )
            .await
        });
        let accept = |job: Option<InputJob>| match job {
            Some(InputJob::Inject { event, reply, .. }) => {
                let _ = reply.send(Ok(()));
                event
            }
            _ => panic!("expected an input event"),
        };
        let mut commit = jobs.next().await;
        let on_its_way = injected.recv().await;
        assert!(matches!(on_its_way, Some(InputJob::MoveRefused)));
        assert_eq!(accept(injected.recv().await), motion, "motion never waits");
        assert_eq!(
            replies.recv().await,
            Some(WireMessage::Pong { timestamp_ms: 5 })
        );
        let early = timeout(Duration::from_millis(60), injected.recv()).await;
        assert!(early.is_err(), "the key overtook the clipboard commit");
        commit.written();
        drop(commit);
        assert_eq!(accept(injected.recv().await), key);
        reader.await.unwrap().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_paste_is_dropped_when_the_clipboard_content_did_not_arrive() {
        use super::super::clipboard::HeldJobs;
        if query_active_input_desktop().ok() != Some(DesktopKind::Default) {
            eprintln!("skipped: the interactive desktop is locked or unavailable");
            return;
        }
        let key = |scancode, pressed| InputEvent::Key {
            scancode,
            extended: false,
            pressed,
            virtual_key: None,
        };
        let (ctrl, v, other) = (0x1d, 0x2f, 0x1e);
        let typed = [
            key(ctrl, true),
            key(v, true),
            key(v, false),
            key(other, true),
            key(other, false),
            key(ctrl, false),
        ];
        let mut stream = encode_wire_message(&WireMessage::ClipboardText {
            text: "payload".into(),
            sequence: 1,
        })
        .unwrap();
        for event in &typed {
            stream.extend(encode_wire_message(&WireMessage::Input(event.clone())).unwrap());
        }
        for written in [true, false] {
            let (session, dir) = clipboard_fixture();
            let shared = Arc::new(session);
            let (_layout, snapshot) =
                watch::channel(Arc::new(SessionSnapshot::initial(sample_monitors(), false)));
            let (worker, mut jobs) = HeldJobs::worker(&shared);
            let (input, mut injected) = mpsc::channel(8);
            let keys = PasteKeys::default();
            let paste_keys = keys.clone();
            let stream = stream.clone();
            let reader = tokio::spawn(async move {
                read_session_controls(
                    &mut stream.as_slice(),
                    shared,
                    mpsc::channel(1).0,
                    InputActor {
                        tx: input,
                        allow_uac: Arc::default(),
                        paste_keys,
                    },
                    mpsc::channel(4).0,
                    snapshot,
                    Arc::new(worker),
                    mpsc::channel(1).0,
                    super::super::video::CaptureRefresh::for_test(),
                )
                .await
            });
            let mut commit = jobs.next().await;
            if written {
                commit.written();
            }
            drop(commit);
            let mut seen = Vec::new();
            while let Some(job) = injected.recv().await {
                if let InputJob::Inject { event, reply, .. } = job {
                    keys.tried(&event, true);
                    let _ = reply.send(Ok(()));
                    seen.push(event);
                }
            }
            let mut expected = typed.to_vec();
            if !written {
                expected.remove(1);
            }
            assert_eq!(seen, expected, "written: {written}");
            let _ = reader.await;
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn nothing_is_clicked_where_the_pointer_only_was_before_a_failed_move() {
        let to = |norm_x| InputEvent::MouseMove {
            monitor_id: 1,
            norm_x,
            norm_y: 0.5,
        };
        let button = |button, pressed| InputEvent::MouseButton {
            button,
            pressed,
            suppress_edge_snap: false,
        };
        let wheel = || InputEvent::MouseWheel {
            delta_x: 0,
            delta_y: 120,
        };
        let key = |pressed| InputEvent::Key {
            scancode: 30,
            extended: false,
            pressed,
            virtual_key: None,
        };
        let (left, right) = (MouseButtonKind::Left, MouseButtonKind::Right);
        let mut pointer = PointerPlace::default();
        let mut check = |event: InputEvent, sent: bool| {
            assert_eq!(pointer.admits(&event), sent, "{event:?}");
            if sent {
                // Each move to the left edge fails.
                pointer.tried(&event, event != to(0.0));
            }
        };
        for (event, sent) in [
            (to(0.5), true),
            (button(left, true), true),
            (to(0.0), true),
            (wheel(), false),
            (button(right, true), false),
            (button(right, false), false),
            // A repeated press of what is down must not swallow its release.
            (button(left, true), false),
            (button(left, false), true),
            (key(true), true),
            (key(false), true),
            (button(left, true), false),
            (to(0.7), true),
            (button(left, false), false),
            (wheel(), true),
            (button(right, true), true),
            (button(right, false), true),
            (button(right, true), true),
        ] {
            check(event, sent);
        }
        // Once everything was let go, a new click is dropped as a whole.
        pointer.released();
        pointer.wrong = true;
        assert!(!pointer.admits(&button(right, true)));
        assert!(!pointer.admits(&button(right, false)));

        // A press that did not arrive takes its release with it, and only that one.
        let mut pointer = PointerPlace::default();
        for arrived in [false, true] {
            assert!(pointer.admits(&button(right, true)));
            pointer.tried(&button(right, true), arrived);
            assert_eq!(pointer.admits(&button(right, false)), arrived);
        }
    }

    #[tokio::test]
    async fn the_input_thread_learns_of_a_move_that_the_reader_refused() {
        if query_active_input_desktop().ok() != Some(DesktopKind::Default) {
            eprintln!("skipped: the interactive desktop is locked or unavailable");
            return;
        }
        let (session, dir) = clipboard_fixture();
        let monitors = sample_monitors();
        let unknown = monitors.iter().map(|m| m.id).max().unwrap() + 1;
        let mut stream = Vec::new();
        for message in [
            WireMessage::Input(InputEvent::MouseMove {
                monitor_id: unknown,
                norm_x: 0.5,
                norm_y: 0.5,
            }),
            WireMessage::SessionControl(ControlCommand::Disconnect {
                reason: "done".into(),
            }),
        ] {
            stream.extend(encode_wire_message(&message).unwrap());
        }
        let shared = Arc::new(session);
        let (_layout, snapshot) =
            watch::channel(Arc::new(SessionSnapshot::initial(monitors, false)));
        let (worker, _jobs) = super::super::clipboard::HeldJobs::worker(&shared);
        let (tx, mut jobs) = mpsc::channel(4);
        read_session_controls(
            &mut stream.as_slice(),
            shared,
            mpsc::channel(1).0,
            InputActor {
                tx,
                allow_uac: Arc::default(),
                paste_keys: PasteKeys::default(),
            },
            mpsc::channel(4).0,
            snapshot,
            Arc::new(worker),
            mpsc::channel(1).0,
            super::super::video::CaptureRefresh::for_test(),
        )
        .await
        .unwrap();
        assert!(matches!(jobs.recv().await, Some(InputJob::MoveRefused)));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Two monitors are shown and one of them can no longer be captured. Its picture stands
    /// still, so nothing may be typed or clicked there until it moves again.
    #[tokio::test]
    async fn no_input_reaches_a_monitor_that_is_not_captured() {
        // The reader runs on this test thread and the actor never injects native input.
        let (mut session, dir, _console) = control_fixture();
        session.extensions.push(EXT_QUICK_ACTION_CHORD.into());
        let shared = Arc::new(session);
        let mut monitors = sample_monitors();
        monitors.truncate(1);
        let first = monitors[0].id;
        let second = first + 1;
        monitors.push(MonitorInfo {
            id: second,
            origin_x: monitors[0].origin_x + monitors[0].width as i32,
            is_primary: false,
            ..monitors[0].clone()
        });
        let mut layout = SessionSnapshot::initial(monitors, false);
        layout.active_ids = vec![first, second];
        let (_layout, snapshot) = watch::channel(Arc::new(layout));

        let to = |monitor_id| InputEvent::MouseMove {
            monitor_id,
            norm_x: 0.5,
            norm_y: 0.5,
        };
        let click = |pressed| InputEvent::MouseButton {
            button: MouseButtonKind::Left,
            pressed,
            suppress_edge_snap: false,
        };
        let wheel = || InputEvent::MouseWheel {
            delta_x: 0,
            delta_y: 120,
        };
        let key = |pressed| InputEvent::Key {
            scancode: 30,
            extended: false,
            pressed,
            virtual_key: None,
        };
        let text = InputEvent::UnicodeChar {
            ch: 'a',
            pressed: true,
        };

        // Stands for the input thread, with the same rules for buttons and paste keys.
        let (tx, mut jobs) = mpsc::channel(4);
        let paste_keys = PasteKeys::default();
        let keys = paste_keys.clone();
        let done = Arc::new(Mutex::new(Vec::new()));
        let log = done.clone();
        let refuses = Arc::new(AtomicBool::new(false));
        let refused = refuses.clone();
        let acting = tokio::spawn(async move {
            let mut pointer = PointerPlace::default();
            while let Some(job) = jobs.recv().await {
                match job {
                    InputJob::Inject {
                        event: event @ InputEvent::MouseMove { .. },
                        reply,
                        ..
                    } if refused.load(Ordering::Acquire) => {
                        pointer.tried(&event, false);
                        let _ = reply.send(Err("SendInput inserted 0/1 events".into()));
                    }
                    InputJob::Inject { event, reply, .. } => {
                        if pointer.admits(&event) {
                            pointer.tried(&event, true);
                            keys.tried(&event, true);
                            log.lock().unwrap().push(event);
                        }
                        let _ = reply.send(Ok(()));
                    }
                    InputJob::ReleaseAll { reply } => {
                        pointer.released();
                        keys.released();
                        log.lock().unwrap().push(InputEvent::ReleaseAllKeys);
                        let _ = reply.send(Ok(0));
                    }
                    InputJob::MoveRefused => pointer.wrong = true,
                    _ => panic!("unexpected job"),
                }
            }
        });
        let (worker, _jobs) = super::super::clipboard::HeldJobs::worker(&shared);
        let commits = worker.commits().clone();
        let (mut viewer, mut reader) = tokio::io::duplex(64 * 1024);
        let (ctl, mut commands) = mpsc::channel(1);
        let (responses, mut answers) = mpsc::channel(4);
        let reading = read_session_controls(
            &mut reader,
            shared.clone(),
            ctl,
            InputActor {
                tx,
                allow_uac: Arc::default(),
                paste_keys,
            },
            responses,
            snapshot,
            Arc::new(worker),
            mpsc::channel(1).0,
            super::super::video::CaptureRefresh::for_test(),
        );
        let watching = async {
            // Sends the events and returns what was done for them.
            let mut send = async |events: Vec<InputEvent>| {
                for event in events {
                    let frame = encode_wire_message(&WireMessage::Input(event)).unwrap();
                    viewer.write_all(&frame).await.unwrap();
                }
                // It comes out behind them.
                let last = WireMessage::SessionControl(ControlCommand::RequestKeyframe);
                let frame = encode_wire_message(&last).unwrap();
                viewer.write_all(&frame).await.unwrap();
                commands.recv().await.unwrap();
                std::mem::take(&mut *done.lock().unwrap())
            };
            let all = |id| {
                vec![
                    to(id),
                    click(true),
                    click(false),
                    wheel(),
                    key(true),
                    key(false),
                ]
            };
            assert_eq!(send(all(second)).await, all(second));
            assert_eq!(send(vec![click(true)]).await, [click(true)]);

            // What is held there is let go at once, although the viewer sends nothing.
            shared.unseen.hide(&[second]);
            timeout(Duration::from_secs(5), async {
                while done.lock().unwrap().is_empty() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("nothing was let go");
            // A click without a move goes nowhere.
            let still = vec![click(false), click(true), click(false), wheel()];
            let let_go = [InputEvent::ReleaseAllKeys, click(false)];
            assert_eq!(send(still).await, let_go);
            assert_eq!(send(vec![text.clone()]).await, []);
            assert_eq!(send(all(second)).await, [key(false)]);
            // The other monitor can be used all the time.
            assert_eq!(send(all(first)).await, all(first));
            let into_the_dark = vec![to(second), click(true), click(false)];
            assert_eq!(send(into_the_dark).await, [InputEvent::ReleaseAllKeys]);
            // A move to a monitor that is not shown does not get the pointer out of there.
            assert_eq!(send(vec![to(second + 1), key(true)]).await, []);
            shared.unseen.shown(second, &AtomicBool::new(false));
            // The pointer is still somewhere else.
            assert_eq!(send(vec![click(true), click(false)]).await, []);
            assert_eq!(send(all(second)).await, all(second));
            // The monitor is lost, and Windows refuses the move away from it. So the pointer is
            // still where nobody sees it.
            shared.unseen.hide(&[second]);
            refuses.store(true, Ordering::Release);
            let refused = vec![to(first), key(true), click(true), wheel(), text.clone()];
            assert_eq!(send(refused).await, [InputEvent::ReleaseAllKeys]);
            refuses.store(false, Ordering::Release);
            assert_eq!(send(all(first)).await, all(first));
            shared.unseen.shown(second, &AtomicBool::new(false));
            assert_eq!(send(all(second)).await, all(second));
            // From here on the content for a paste is missing, so a press that pastes is dropped.
            let mut missing = commits.begin();
            let press = |(scancode, extended)| InputEvent::Key {
                scancode,
                extended,
                pressed: true,
                virtual_key: None,
            };
            let (ctrl, alt, alt_gr) = ((0x1d, false), (0x38, false), (0x38, true));
            let v = || press((0x2f, false));
            let all_up = || vec![InputEvent::ReleaseAllKeys];
            // Everything is let go while the picture stands still. What the viewer held before or
            // pressed then, it still holds afterwards.
            for (held, pressed, then, expected) in [
                // Alt is not down here, so it is a paste.
                (vec![alt], vec![], vec![ctrl], vec![press(ctrl)]),
                (vec![], vec![alt], vec![ctrl], vec![press(ctrl)]),
                // Somebody at this PC may press Ctrl now.
                (vec![ctrl], vec![], vec![], vec![]),
                (vec![], vec![ctrl], vec![], vec![]),
                // It is a paste only because of that.
                (vec![], vec![], vec![], vec![v()]),
            ] {
                let presses = |keys: Vec<_>| keys.into_iter().map(press).collect::<Vec<_>>();
                let held = presses(held);
                assert_eq!(send(held.clone()).await, held);
                shared.unseen.hide(&[second]);
                assert_eq!(send(presses(pressed)).await, all_up());
                shared.unseen.shown(second, &AtomicBool::new(false));
                let mut then = presses(then);
                then.push(v());
                assert_eq!(send(then).await, expected);
                assert_eq!(send(all_up()).await, all_up());
            }
            // This types a character with some keyboards.
            let typed = vec![press(ctrl), press(alt_gr), v()];
            assert_eq!(send(typed.clone()).await, typed);
            assert_eq!(send(all_up()).await, all_up());
            // A shortcut of the toolbar pastes with its own keys. Alt can be let go before it.
            let step = |(scancode, extended), pressed| tailnet_desk_protocol::KeyChordStep {
                scancode,
                extended,
                pressed,
                virtual_key: None,
            };
            let chord = || {
                let steps = vec![
                    step(ctrl, true),
                    step((0x2f, false), true),
                    step((0x2f, false), false),
                    step(ctrl, false),
                ];
                vec![InputEvent::KeyChord { steps }]
            };
            assert_eq!(send(vec![press(alt)]).await, [press(alt)]);
            assert_eq!(send(chord()).await, []);
            missing.written();
            drop(missing);
            assert_eq!(send(chord()).await, chord());
            assert_eq!(send(all_up()).await, all_up());
            // A shortcut does not get there either, and the viewer is told. The monitor can also
            // be hidden while the shortcut waits for the clipboard.
            assert!(answers.try_recv().is_err());
            for waits in [false, true] {
                let mut commit = commits.begin();
                if !waits {
                    shared.unseen.hide(&[second]);
                    commit.written();
                    drop(commit);
                    assert_eq!(send(chord()).await, all_up());
                } else {
                    let hidden = async {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        shared.unseen.hide(&[second]);
                        commit.written();
                        drop(commit);
                    };
                    let (done, ()) = tokio::join!(send(chord()), hidden);
                    assert_eq!(done, all_up());
                }
                assert!(matches!(
                    answers.try_recv(),
                    Ok(WireMessage::Error {
                        code: ErrorCode::Unauthorized,
                        ..
                    })
                ));
                shared.unseen.shown(second, &AtomicBool::new(false));
            }
            assert_eq!(send(all(second)).await, all(second));
            // None of them is captured.
            shared.unseen.hide(&[first, second]);
            let nothing = [InputEvent::ReleaseAllKeys, key(false)];
            assert_eq!(send(all(first)).await, nothing);
            let end = WireMessage::SessionControl(ControlCommand::Disconnect {
                reason: "done".into(),
            });
            let frame = encode_wire_message(&end).unwrap();
            viewer.write_all(&frame).await.unwrap();
        };
        let both = async { tokio::join!(reading, watching) };
        let (read, ()) = timeout(Duration::from_secs(60), both).await.unwrap();
        read.unwrap();
        acting.await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The desktop cannot be read for a moment, just when the viewer lets go of a key. Or the
    /// input thread refuses that. The viewer goes on sending, so no timeout helps.
    #[tokio::test]
    async fn a_release_that_cannot_be_passed_on_lets_go_of_that_key_alone() {
        use crate::desktop::SIMULATED_DESKTOP;
        let (session, dir, _console) = control_fixture();
        let shared = Arc::new(session);
        let (layout, snapshot) =
            watch::channel(Arc::new(SessionSnapshot::initial(sample_monitors(), false)));
        let (worker, _jobs) = super::super::clipboard::HeldJobs::worker(&shared);
        let (tx, mut jobs) = mpsc::channel(4);
        let done = Mutex::new(Vec::new());
        let refuses = AtomicBool::new(false);
        let acting = async {
            let mut pointer = PointerPlace::default();
            while let Some(job) = jobs.recv().await {
                match job {
                    InputJob::Inject { event, reply, .. } => {
                        let admitted = pointer.admits(&event);
                        let refused = admitted && refuses.load(Ordering::Acquire);
                        if admitted {
                            pointer.tried(&event, !refused);
                        }
                        let result = if refused {
                            Err("Previous input cleanup pending".into())
                        } else {
                            done.lock().unwrap().extend(admitted.then_some(event));
                            Ok(())
                        };
                        let _ = reply.send(result);
                    }
                    InputJob::MoveRefused => pointer.wrong = true,
                    InputJob::ReleaseAll { reply } => {
                        done.lock().unwrap().push(InputEvent::ReleaseAllKeys);
                        let _ = reply.send(Ok(1));
                    }
                    InputJob::LetGo { event, reply } => {
                        done.lock().unwrap().push(event);
                        let _ = reply.send(());
                    }
                    _ => {}
                }
            }
        };
        let (responses, mut pongs) = mpsc::channel(4);
        let (mut viewer, mut reader) = tokio::io::duplex(64 * 1024);
        let reading = read_session_controls(
            &mut reader,
            shared.clone(),
            mpsc::channel(1).0,
            InputActor {
                tx,
                allow_uac: Arc::default(),
                paste_keys: PasteKeys::default(),
            },
            responses,
            snapshot,
            Arc::new(worker),
            mpsc::channel(1).0,
            super::super::video::CaptureRefresh::for_test(),
        );
        let key = |pressed| InputEvent::Key {
            scancode: 0x1d,
            extended: false,
            pressed,
            virtual_key: None,
        };
        let button = |pressed| InputEvent::MouseButton {
            button: MouseButtonKind::Left,
            pressed,
            suppress_edge_snap: false,
        };
        let text = |pressed| InputEvent::UnicodeChar { ch: 'a', pressed };
        let sending = async {
            let mut send = async |event: InputEvent| {
                let ping = WireMessage::Ping { timestamp_ms: 1 };
                for message in [WireMessage::Input(event), ping] {
                    let frame = encode_wire_message(&message).unwrap();
                    viewer.write_all(&frame).await.unwrap();
                }
                pongs.recv().await.unwrap();
                std::mem::take(&mut *done.lock().unwrap())
            };
            for (down, up) in [
                (key(true), key(false)),
                (button(true), button(false)),
                (text(true), text(false)),
            ] {
                for unread in [true, false] {
                    assert_eq!(send(down.clone()).await, std::slice::from_ref(&down));
                    if unread {
                        SIMULATED_DESKTOP.set(Some(DesktopKind::Unknown));
                    } else {
                        refuses.store(true, Ordering::Release);
                    }
                    assert_eq!(send(down.clone()).await, [], "{down:?}");
                    let let_go = send(up.clone()).await;
                    assert_eq!(let_go, std::slice::from_ref(&up), "{unread}");
                    SIMULATED_DESKTOP.set(Some(DesktopKind::Default));
                    refuses.store(false, Ordering::Release);
                    assert_eq!(send(up.clone()).await, std::slice::from_ref(&up));
                }
            }
            // A move is dropped, and a click comes when input is taken again. The pointer is
            // still somewhere else, so it waits for the next move.
            let to = InputEvent::MouseMove {
                monitor_id: sample_monitors()[0].id,
                norm_x: 0.5,
                norm_y: 0.5,
            };
            let screens = |monitors| {
                let old = layout.borrow().clone();
                layout.send_replace(Arc::new(SessionSnapshot {
                    epoch: old.epoch + 1,
                    monitors,
                    ..(*old).clone()
                }));
            };
            // The reader finds that the session is not held, and then it is paused.
            let pause_behind_the_check = || {
                let (locked, is_locked) = std::sync::mpsc::channel();
                let shared = shared.clone();
                thread::spawn(move || {
                    let _inner = shared.inner.lock().unwrap();
                    locked.send(()).unwrap();
                    thread::sleep(Duration::from_millis(100));
                    shared.privacy.set(true);
                });
                is_locked.recv().unwrap();
            };
            for reason in ["desktop", "pause", "late pause", "view only", "no screens"] {
                let blocks = |on: bool| match reason {
                    "desktop" => SIMULATED_DESKTOP.set(Some(if on {
                        DesktopKind::Unknown
                    } else {
                        DesktopKind::Default
                    })),
                    "late pause" if on => pause_behind_the_check(),
                    "pause" | "late pause" => shared.privacy.set(on),
                    "view only" => assert!(shared.set_view_only(on)),
                    _ => screens(if on { vec![] } else { sample_monitors() }),
                };
                let to = || to.clone();
                assert_eq!(send(to()).await, [to()], "{reason}");
                blocks(true);
                assert_eq!(send(to()).await, [], "{reason}");
                blocks(false);
                assert_eq!(send(button(true)).await, [], "{reason}");
                assert_eq!(send(button(false)).await, [], "{reason}");
                for event in [to(), button(true), button(false)] {
                    assert_eq!(send(event.clone()).await, [event], "{reason}");
                }
            }
            let end = WireMessage::SessionControl(ControlCommand::Disconnect {
                reason: "done".into(),
            });
            let end = encode_wire_message(&end).unwrap();
            viewer.write_all(&end).await.unwrap();
        };
        let all = async { tokio::join!(reading, sending, acting) };
        let (read, (), ()) = timeout(Duration::from_secs(60), all).await.unwrap();
        read.unwrap();
        SIMULATED_DESKTOP.set(None);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The clipboard of the viewer is on its way while the monitors change, the host pauses
    /// for a moment or the session may only look. Nothing is taken, so the viewer has to know
    /// it, and the paste key behind it must do nothing.
    #[tokio::test]
    async fn clipboard_content_that_is_dropped_is_refused_and_not_pasted_over() {
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Meanwhile {
            Nothing,
            Held,
            Paused,
            ShortPause,
            ViewOnly,
        }
        use Meanwhile::{Held, Nothing, Paused, ShortPause, ViewOnly};
        if query_active_input_desktop().ok() != Some(DesktopKind::Default) {
            eprintln!("skipped: the interactive desktop is locked or unavailable");
            return;
        }
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.resize(
            2 * tailnet_desk_protocol::CLIPBOARD_IMAGE_CHUNK_BYTES + 1,
            0,
        );
        let encode = tailnet_desk_protocol::encode_clipboard_image_chunks;
        let image = encode(1, 4, 4, &png).unwrap();
        let ends = |frames: &[Vec<u8>]| frames.iter().map(|f| ends_image(f)).collect::<Vec<_>>();
        assert_eq!(ends(&image), [false, false, true]);
        let small = encode(2, 4, 4, &png[..100]).unwrap();
        assert_eq!(ends(&small), [true]);
        assert!(ends_image(b"broken"));
        let text = |text: String| {
            let message = WireMessage::ClipboardText { text, sequence: 3 };
            vec![encode_wire_message(&message).unwrap()]
        };
        let short = text("text".into());
        let long = text("a".repeat(1024 * 1024 + 1));
        let mut broken = short[0][..FRAME_HEADER_LEN].to_vec();
        broken[8..12].copy_from_slice(&1u32.to_be_bytes());
        broken.push(b'{');
        let broken = vec![broken];
        let mut empty = short[0][..FRAME_HEADER_LEN].to_vec();
        empty[8..12].copy_from_slice(&0u32.to_be_bytes());
        let empty = vec![empty];
        let (busy, refused) = (clipboard_answer::BUSY, clipboard_answer::REFUSED);
        // What is sent, what happens before which frame, the answer.
        for (frames, meanwhile, before, told) in [
            (&image, Nothing, 0, None),
            (&image, Held, 0, Some(busy)),
            (&image, Held, 1, Some(busy)),
            (&image, Held, 2, Some(busy)),
            (&image, ShortPause, 1, Some(busy)),
            (&image, Paused, 1, Some(refused)),
            (&image, ViewOnly, 0, Some(refused)),
            (&small, Nothing, 0, None),
            (&small, Held, 0, Some(busy)),
            (&short, Nothing, 0, None),
            (&short, Held, 0, Some(busy)),
            (&short, Paused, 0, Some(refused)),
            (&short, ViewOnly, 0, Some(refused)),
            (&long, Nothing, 0, Some(refused)),
            (&broken, Nothing, 0, Some(refused)),
            (&empty, Nothing, 0, Some(refused)),
        ] {
            let what = format!("{} frames, {meanwhile:?} {before}", frames.len());
            let (session, dir) = clipboard_fixture();
            let shared = Arc::new(session);
            let (_layout, snapshot) =
                watch::channel(Arc::new(SessionSnapshot::initial(sample_monitors(), false)));
            let (worker, _jobs) = super::super::clipboard::HeldJobs::worker(&shared);
            let worker = Arc::new(worker);
            let (tx, mut jobs) = mpsc::channel(4);
            let acting = tokio::spawn(async move {
                while let Some(job) = jobs.recv().await {
                    match job {
                        InputJob::Inject { reply, .. } => drop(reply.send(Ok(()))),
                        InputJob::ReleaseAll { reply } => drop(reply.send(Ok(0))),
                        _ => {}
                    }
                }
            });
            let (responses, mut pongs) = mpsc::channel(4);
            let (mut viewer, mut reader) = tokio::io::duplex(8 * 1024 * 1024);
            let reading = read_session_controls(
                &mut reader,
                shared.clone(),
                mpsc::channel(1).0,
                InputActor {
                    tx,
                    allow_uac: Arc::default(),
                    paste_keys: PasteKeys::default(),
                },
                responses,
                snapshot,
                worker.clone(),
                mpsc::channel(1).0,
                super::super::video::CaptureRefresh::for_test(),
            );
            let sending = async {
                for (index, frame) in frames.iter().enumerate() {
                    if index == before {
                        match meanwhile {
                            Nothing => {}
                            Held => shared.scope_held.store(true, Ordering::Release),
                            Paused => shared.privacy.set(true),
                            ShortPause => {
                                shared.privacy.set(true);
                                shared.privacy.set(false);
                            }
                            ViewOnly => assert!(shared.set_view_only(true)),
                        }
                        // The reader learns of a pause while it waits.
                        for _ in 0..20 {
                            tokio::task::yield_now().await;
                        }
                    }
                    viewer.write_all(frame).await.unwrap();
                    let ping = WireMessage::Ping { timestamp_ms: 1 };
                    let ping = encode_wire_message(&ping).unwrap();
                    viewer.write_all(&ping).await.unwrap();
                    pongs.recv().await.unwrap();
                    let answered = shared.refusals.take();
                    let last = index + 1 == frames.len();
                    let told = told.filter(|_| last).map(clipboard_answer::message);
                    assert_eq!(answered, told, "{what}, after {index}");
                }
                let end = WireMessage::SessionControl(ControlCommand::Disconnect {
                    reason: "done".into(),
                });
                let end = encode_wire_message(&end).unwrap();
                viewer.write_all(&end).await.unwrap();
            };
            let both = async { tokio::join!(reading, sending) };
            let (read, ()) = timeout(Duration::from_secs(60), both).await.unwrap();
            read.unwrap();
            assert_eq!(worker.commits().is_idle(), told.is_some(), "{what}");
            if told.is_some() {
                let old = worker.commits().would_paste_old(clipboard_sequence);
                assert!(old, "{what}");
            }
            acting.await.unwrap();
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_pause_toggled_while_input_starts_is_still_noticed() {
        let (shared, dir) = clipboard_fixture();
        let layout = Arc::new(SessionSnapshot::initial(sample_monitors(), false));
        let bounds = VirtualDesktopBounds::from_monitors(&layout.monitors).unwrap();
        let (mut updates, input) = watch_privacy_before(&shared.privacy, || {
            let input = InputActor::spawn(false, Arc::default(), shared.privacy.clone()).unwrap();
            let (reply, released) = oneshot::channel();
            input.tx.try_send(InputJob::ReleaseAll { reply }).unwrap();
            // The thread now remembers the generation from before the toggle.
            tokio::task::block_in_place(|| released.blocking_recv().unwrap().unwrap());
            shared.privacy.set(true);
            shared.privacy.set(false);
            input
        });
        let key = InputEvent::ReleaseAllKeys;
        assert!(input.inject(key.clone(), &layout, bounds).await.is_err());
        timeout(Duration::from_secs(1), updates.changed())
            .await
            .expect("the toggle was missed")
            .unwrap();
        input.release_all().await.unwrap();
        input.inject(key, &layout, bounds).await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Only the clipboard is lost with its thread. The connection goes on.
    #[tokio::test]
    async fn a_session_goes_on_after_the_clipboard_thread_ended() {
        if query_active_input_desktop().ok() != Some(DesktopKind::Default) {
            eprintln!("skipped: the interactive desktop is locked or unavailable");
            return;
        }
        let (session, dir) = clipboard_fixture();
        let shared = Arc::new(session);
        let first = SessionSnapshot::initial(sample_monitors(), false);
        let (_layout, snapshot) = watch::channel(Arc::new(first));
        let (worker, jobs) = super::super::clipboard::HeldJobs::worker(&shared);
        drop(jobs);
        let (responses, mut pongs) = mpsc::channel(4);
        let (mut viewer, mut reader) = tokio::io::duplex(64 * 1024);
        let reading = read_session_controls(
            &mut reader,
            shared.clone(),
            mpsc::channel(1).0,
            InputActor {
                tx: mpsc::channel(1).0,
                allow_uac: Arc::default(),
                paste_keys: PasteKeys::default(),
            },
            responses,
            snapshot,
            Arc::new(worker),
            mpsc::channel(1).0,
            super::super::video::CaptureRefresh::for_test(),
        );
        let encode = |message| encode_wire_message(&message).unwrap();
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.resize(100, 0);
        let image = tailnet_desk_protocol::encode_clipboard_image_chunks(1, 4, 4, &png).unwrap();
        let requests = [
            encode(WireMessage::ClipboardText {
                text: "text".into(),
                sequence: 1,
            }),
            image.concat(),
            encode(WireMessage::SessionControl(
                ControlCommand::RequestClipboard,
            )),
        ];
        let asking = async {
            for (index, request) in requests.iter().enumerate() {
                viewer.write_all(request).await.unwrap();
                let ping = encode(WireMessage::Ping { timestamp_ms: 1 });
                viewer.write_all(&ping).await.unwrap();
                assert!(pongs.recv().await.is_some(), "ended by request {index}");
                let refused = clipboard_answer::message(clipboard_answer::REFUSED);
                assert_eq!(shared.refusals.take(), Some(refused), "request {index}");
            }
            let end = encode(WireMessage::SessionControl(ControlCommand::Disconnect {
                reason: "done".into(),
            }));
            viewer.write_all(&end).await.unwrap();
        };
        let both = async { tokio::join!(reading, asking) };
        let (read, ()) = timeout(Duration::from_secs(30), both).await.unwrap();
        read.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn clipboard_admission_distinguishes_pressure_from_worker_shutdown() {
        assert_eq!(clipboard_refusal(Ok(())), None);
        assert_eq!(
            clipboard_refusal(Err(QueueError::Full)),
            Some(clipboard_answer::BUSY)
        );
        assert_eq!(
            clipboard_refusal(Err(QueueError::Closed)),
            Some(clipboard_answer::REFUSED)
        );
    }

    #[test]
    fn clipboard_is_paused_on_winlogon_even_when_uac_control_is_active() {
        let (shared, dir) = clipboard_fixture();
        let transfer_only = SessionShared::new(
            "transfer".into(),
            shared.peer.clone(),
            vec![EXT_FILE_TRANSFER.into()],
            false,
            shared.worker_state.clone(),
            Arc::default(),
        );
        assert_eq!(transfer_only.clipboard_watch_epoch(), None);
        assert!(!transfer_only.allows_clipboard_send(0));

        // Default desktop: clipboard allowed.
        let ep0 = shared.clipboard_epoch();
        assert!(shared.allows_clipboard_send(ep0));
        assert!(shared.allows_clipboard_receive(ep0));
        assert_eq!(shared.clipboard_watch_epoch(), Some(ep0));

        // Transition to Winlogon with UAC control active and ACKed.
        shared.apply_transition(
            1,
            DesktopKind::Winlogon,
            true,
            false,
            true,
            VddPermissions::default(),
        );
        shared.ack_epoch(1, DesktopKind::Winlogon, true);
        let summary = shared.summary();
        assert_eq!(summary.active_desktop, DesktopKind::Winlogon);
        assert!(summary.uac_control_active);
        let ep1 = shared.clipboard_epoch();
        assert!(!shared.allows_clipboard_send(ep1));
        assert!(!shared.allows_clipboard_receive(ep1));
        assert_eq!(shared.clipboard_watch_epoch(), None);

        // Return to Default and ACK -> clipboard resumes cleanly.
        shared.apply_transition(
            2,
            DesktopKind::Default,
            true,
            false,
            true,
            VddPermissions::default(),
        );
        shared.ack_epoch(2, DesktopKind::Default, true);
        let ep2 = shared.clipboard_epoch();
        assert!(shared.allows_clipboard_send(ep2));
        assert!(shared.allows_clipboard_receive(ep2));
        assert_eq!(shared.clipboard_watch_epoch(), Some(ep2));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_uac_control_honors_live_option_toggle_and_blocks_view_only() {
        let (shared, dir) = clipboard_fixture();
        // Default OFF for fresh host configurations.
        assert!(!shared.allows_uac_control());

        // Explicit opt-in enables UAC control for non-view-only sessions.
        let mut opts = shared.options();
        opts.allow_uac_control = true;
        shared.worker_state.set_options(opts.clone());
        assert!(shared.allows_uac_control());

        // Mid-session toggle OFF immediately disables UAC control.
        opts.allow_uac_control = false;
        shared.worker_state.set_options(opts.clone());
        assert!(!shared.allows_uac_control());

        // Toggle back ON restores UAC control.
        opts.allow_uac_control = true;
        shared.worker_state.set_options(opts);
        assert!(shared.allows_uac_control());

        // Transition to Winlogon active, then switching to view_only immediately disables UAC.
        shared.apply_transition(
            1,
            DesktopKind::Winlogon,
            true,
            false,
            true,
            VddPermissions::default(),
        );
        shared.ack_epoch(1, DesktopKind::Winlogon, true);
        assert!(shared.summary().uac_control_active);

        shared.set_view_only(true);
        assert!(!shared.allows_uac_control());
        assert!(!shared.summary().uac_control_active);

        // View-only session constructed from scratch also never permits UAC control.
        let view_only_session = SessionShared::new(
            "sess-vo".into(),
            shared.peer.clone(),
            vec![EXT_DESKTOP_STATE.into()],
            true,
            shared.worker_state.clone(),
            Arc::default(),
        );
        assert!(!view_only_session.allows_uac_control());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn codec_feedback_allowed_in_view_only_without_privilege_escalation_and_ignored_when_unnegotiated(
    ) {
        use tailnet_desk_protocol::{
            encode_wire_message, CodecFailReason, VideoCodec, VideoCodecPreference, EXT_VIDEO_HEVC,
        };

        // Case A: ViewOnly + videoHevc negotiated -> codec messages apply without
        // ever relaxing view_only or permitting input/SAS.
        let (mut shared, dir) = clipboard_fixture();
        shared.extensions.push(EXT_DESKTOP_STATE.into());
        shared.extensions.push(EXT_VIDEO_HEVC.into());
        shared.codec = Arc::new(super::super::codec::CodecControl::new(
            true,
            None,
            std::time::Instant::now(),
        ));
        shared.set_view_only(true);
        let shared = Arc::new(shared);

        let (mut client, mut server) = tokio::io::duplex(8192);
        let (ctl_tx, _ctl_rx) = mpsc::channel(16);
        let (resp_tx, mut resp_rx) = mpsc::channel(16);
        let (vdd_tx, _vdd_rx) = mpsc::channel(4);
        let (clip_tx, _clip_rx) = mpsc::channel(4);
        let (_snap_tx, snap_rx) =
            watch::channel(Arc::new(SessionSnapshot::initial(sample_monitors(), false)));
        let input =
            InputActor::spawn(false, shared.scope_held.clone(), shared.privacy.clone()).unwrap();
        let clip =
            Arc::new(ClipboardWorker::spawn(shared.clone(), snap_rx.clone(), clip_tx).unwrap());
        let refresh = super::super::video::CaptureRefresh::for_test();

        let reader_task = tokio::spawn({
            let shared = shared.clone();
            let refresh = refresh.clone();
            async move {
                read_session_controls(
                    &mut server,
                    shared,
                    ctl_tx,
                    input,
                    resp_tx,
                    snap_rx,
                    clip,
                    vdd_tx,
                    refresh,
                )
                .await
            }
        });

        for msg in [
            WireMessage::VideoCodecFeedback {
                monitor_id: 1,
                failed_codec: VideoCodec::HevcAnnexB,
                reason: CodecFailReason::DecodeError,
                last_good_seq: 10,
            },
            WireMessage::SessionControl(ControlCommand::SetVideoCodec {
                preference: VideoCodecPreference::H264,
            }),
            WireMessage::Input(InputEvent::MouseMove {
                monitor_id: 0,
                norm_x: 0.5,
                norm_y: 0.5,
            }),
            WireMessage::SessionControl(ControlCommand::SendSas),
            WireMessage::Ping { timestamp_ms: 77 },
            WireMessage::SessionControl(ControlCommand::Disconnect {
                reason: "done".into(),
            }),
        ] {
            let bytes = encode_wire_message(&msg).unwrap();
            client.write_all(&bytes).await.unwrap();
        }

        reader_task.await.unwrap().unwrap();
        assert!(shared.is_view_only(), "ViewOnly must never be escalated");
        assert!(!shared.codec.hevc_allowed());
        assert_eq!(
            shared.codec.take_monitor_failures(1),
            super::super::codec::FAILED_HEVC
        );
        let mut saw_unauthorized = false;
        let mut saw_pong = false;
        while let Ok(msg) = resp_rx.try_recv() {
            match msg {
                WireMessage::Error {
                    code: ErrorCode::Unauthorized,
                    ..
                } => saw_unauthorized = true,
                WireMessage::Pong { timestamp_ms: 77 } => saw_pong = true,
                _ => {}
            }
        }
        assert!(saw_unauthorized);
        assert!(saw_pong);
        let _ = std::fs::remove_dir_all(dir);

        // Case B: Unnegotiated session -> VideoCodecFeedback and SetVideoCodec are
        // ignored without disconnecting (subsequent Ping still gets Pong).
        let (shared2, dir2) = clipboard_fixture();
        let shared2 = Arc::new(shared2);
        assert!(!shared2.codec.hevc_negotiated());
        let (mut client2, mut server2) = tokio::io::duplex(8192);
        let (ctl_tx2, _ctl_rx2) = mpsc::channel(16);
        let (resp_tx2, mut resp_rx2) = mpsc::channel(16);
        let (vdd_tx2, _vdd_rx2) = mpsc::channel(4);
        let (clip_tx2, _clip_rx2) = mpsc::channel(4);
        let (_snap_tx2, snap_rx2) =
            watch::channel(Arc::new(SessionSnapshot::initial(sample_monitors(), false)));
        let input2 =
            InputActor::spawn(false, shared2.scope_held.clone(), shared2.privacy.clone()).unwrap();
        let clip2 =
            Arc::new(ClipboardWorker::spawn(shared2.clone(), snap_rx2.clone(), clip_tx2).unwrap());
        let refresh2 = super::super::video::CaptureRefresh::for_test();
        let task2 = tokio::spawn({
            let shared2 = shared2.clone();
            async move {
                read_session_controls(
                    &mut server2,
                    shared2,
                    ctl_tx2,
                    input2,
                    resp_tx2,
                    snap_rx2,
                    clip2,
                    vdd_tx2,
                    refresh2,
                )
                .await
            }
        });
        for msg in [
            WireMessage::VideoCodecFeedback {
                monitor_id: 1,
                failed_codec: VideoCodec::HevcAnnexB,
                reason: CodecFailReason::DecodeError,
                last_good_seq: 1,
            },
            WireMessage::SessionControl(ControlCommand::SetVideoCodec {
                preference: VideoCodecPreference::H264,
            }),
            WireMessage::Ping { timestamp_ms: 88 },
            WireMessage::SessionControl(ControlCommand::Disconnect {
                reason: "done".into(),
            }),
        ] {
            let bytes = encode_wire_message(&msg).unwrap();
            client2.write_all(&bytes).await.unwrap();
        }
        task2.await.unwrap().unwrap();
        assert_eq!(shared2.codec.take_monitor_failures(1), 0);
        let mut saw_pong2 = false;
        while let Ok(msg) = resp_rx2.try_recv() {
            if matches!(msg, WireMessage::Pong { timestamp_ms: 88 }) {
                saw_pong2 = true;
            }
        }
        assert!(
            saw_pong2,
            "connection must remain alive after unnegotiated codec messages"
        );
        let _ = std::fs::remove_dir_all(dir2);
    }

    #[tokio::test]
    async fn deferred_codec_feedback_is_released_by_reader_timer_without_dropping() {
        use tailnet_desk_protocol::{
            encode_wire_message, CodecFailReason, VideoCodec, EXT_VIDEO_HEVC,
        };
        let (mut shared, dir) = clipboard_fixture();
        shared.extensions.push(EXT_DESKTOP_STATE.into());
        shared.extensions.push(EXT_VIDEO_HEVC.into());
        shared.codec = Arc::new(super::super::codec::CodecControl::new(
            true,
            None,
            std::time::Instant::now(),
        ));
        let shared = Arc::new(shared);

        let (mut client, mut server) = tokio::io::duplex(8192);
        let (ctl_tx, _ctl_rx) = mpsc::channel(16);
        let (resp_tx, _resp_rx) = mpsc::channel(16);
        let (vdd_tx, _vdd_rx) = mpsc::channel(4);
        let (clip_tx, _clip_rx) = mpsc::channel(4);
        let (_snap_tx, snap_rx) =
            watch::channel(Arc::new(SessionSnapshot::initial(sample_monitors(), false)));
        let input =
            InputActor::spawn(false, shared.scope_held.clone(), shared.privacy.clone()).unwrap();
        let clip =
            Arc::new(ClipboardWorker::spawn(shared.clone(), snap_rx.clone(), clip_tx).unwrap());
        let refresh = super::super::video::CaptureRefresh::for_test();
        let task = tokio::spawn({
            let shared = shared.clone();
            let refresh = refresh.clone();
            async move {
                read_session_controls(
                    &mut server,
                    shared,
                    ctl_tx,
                    input,
                    resp_tx,
                    snap_rx,
                    clip,
                    vdd_tx,
                    refresh,
                )
                .await
            }
        });

        // Two rapid reports on monitor 1: first accepted immediately, second deferred
        // (upgraded to H264 + ResourceExhausted), then monitor 2 hits ResourceExhausted ->
        // when monitor 1's deferred timer fires (~1s), the session must downgrade!
        for msg in [
            WireMessage::VideoCodecFeedback {
                monitor_id: 1,
                failed_codec: VideoCodec::HevcAnnexB,
                reason: CodecFailReason::DecodeError,
                last_good_seq: 1,
            },
            WireMessage::VideoCodecFeedback {
                monitor_id: 1,
                failed_codec: VideoCodec::HevcAnnexB,
                reason: CodecFailReason::ResourceExhausted,
                last_good_seq: 1,
            },
            WireMessage::VideoCodecFeedback {
                monitor_id: 2,
                failed_codec: VideoCodec::HevcAnnexB,
                reason: CodecFailReason::ResourceExhausted,
                last_good_seq: 1,
            },
        ] {
            let bytes = encode_wire_message(&msg).unwrap();
            client.write_all(&bytes).await.unwrap();
        }

        // Wait up to 3s for the 1s deferred timer in read_session_controls to escalate.
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if !shared.codec.hevc_allowed() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("deferred feedback must escalate to session downgrade");

        let disc = encode_wire_message(&WireMessage::SessionControl(ControlCommand::Disconnect {
            reason: "done".into(),
        }))
        .unwrap();
        client.write_all(&disc).await.unwrap();
        task.await.unwrap().unwrap();
        assert!(shared.codec.resume_state().hevc_locked_out);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn desktop_supervisor_policy_only_update_never_sets_desktop_held_or_bumps_epoch() {
        let (mut shared, dir) = clipboard_fixture();
        shared.extensions.extend([
            EXT_DESKTOP_STATE.into(),
            EXT_MULTI_MONITOR_STREAM.into(),
            EXT_VIRTUAL_DISPLAY.into(),
        ]);
        let shared = Arc::new(shared);
        let monitors = sample_monitors();
        let initial = SessionSnapshot::initial(monitors.clone(), false);
        let (snapshot_tx, _snapshot_rx) = watch::channel(Arc::new(initial));
        let (_layouts_tx, layouts_rx) = watch::channel(monitors.clone());
        let (inventory_tx, inventory_rx) = watch::channel(None::<VirtualDisplayStatus>);
        let (responses_tx, mut responses_rx) = mpsc::channel(16);
        let input =
            InputActor::spawn(false, shared.scope_held.clone(), shared.privacy.clone()).unwrap();

        let sup = tokio::spawn({
            let shared = shared.clone();
            let snapshot_tx = snapshot_tx.clone();
            async move {
                run_desktop_supervisor(
                    shared,
                    input,
                    responses_tx,
                    snapshot_tx,
                    layouts_rx,
                    inventory_rx,
                )
                .await
            }
        });

        // 1) Initial epoch=1 barrier (DesktopStateChanged + MonitorLayoutChanged + StateBarrier).
        let mut initial_msgs = Vec::new();
        for _ in 0..3 {
            let msg = timeout(Duration::from_secs(2), responses_rx.recv())
                .await
                .unwrap()
                .unwrap();
            initial_msgs.push(msg);
        }
        assert!(matches!(
            initial_msgs[0],
            WireMessage::DesktopStateChanged { epoch: 1, .. }
        ));
        assert!(matches!(
            initial_msgs[1],
            WireMessage::MonitorLayoutChanged { epoch: 1, .. }
        ));
        assert!(matches!(
            initial_msgs[2],
            WireMessage::StateBarrier { epoch: 1 }
        ));

        // Viewer ACKs epoch=1; desktop_held clears.
        shared.ack_epoch(1, DesktopKind::Default, false);
        assert!(!shared.is_held());
        let media_epoch_before = shared.privacy.media_epoch();

        // 2) Now simulate VDD inventory arriving later (None -> Some(ready)) with NO
        //    desktop/monitor/UAC change. Must emit ONLY a same-epoch MonitorLayoutChanged
        //    WITHOUT setting desktop_held=true, WITHOUT StateBarrier(2), and WITHOUT
        //    bumping MediaGate!
        let mut opts = shared.options();
        opts.allow_remote_vdd_control = true;
        shared.worker_state.set_options(opts);
        inventory_tx.send_replace(Some(VirtualDisplayStatus {
            detected: true,
            driver_name: Some("TailnetDesk VDD".into()),
            display_count: monitors.len() as u32,
            headless_detected: false,
            install_guide_url: String::new(),
            install_guidance_url: String::new(),
            physical_count: monitors.len() as u32,
            virtual_count: 0,
            driver_state: "ready".into(),
            can_add: true,
            add_unavailable_reason: None,
            virtual_duplicated: false,
            can_remove: false,
            managed_monitor_ids: vec![],
            presets: vec![],
        }));

        let update = timeout(Duration::from_secs(2), responses_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(
                update,
                WireMessage::MonitorLayoutChanged {
                    epoch: 1,
                    can_add_virtual: true,
                    ..
                }
            ),
            "policy-only update must emit same-epoch MonitorLayoutChanged, got {update:?}"
        );
        assert!(
            !shared.is_held(),
            "policy-only update must NOT set desktop_held = true"
        );
        assert_eq!(shared.display_epoch(), 1);
        assert_eq!(
            shared.privacy.media_epoch(),
            media_epoch_before,
            "policy-only update must NOT bump MediaGate epoch"
        );
        assert!(
            timeout(Duration::from_millis(250), responses_rx.recv())
                .await
                .is_err(),
            "policy-only update must NOT emit a second StateBarrier"
        );

        // 3) The driver does not answer for a moment, then it does. The viewer hears both by
        //    itself, in a form that every released viewer can read.
        for ready in [false, true] {
            inventory_tx.send_modify(|status| {
                let status = status.as_mut().unwrap();
                status.can_add = ready;
                status.add_unavailable_reason = (!ready).then(|| "busy".into());
            });
            let update = timeout(Duration::from_secs(2), responses_rx.recv())
                .await
                .unwrap()
                .unwrap();
            let wire = tailnet_desk_protocol::encode_wire_message(&update).unwrap();
            let (read, _) = tailnet_desk_protocol::decode_wire_message(&wire).unwrap();
            let WireMessage::MonitorLayoutChanged {
                monitors: sent,
                can_add_virtual,
                vdd_unavailable_reason,
                ..
            } = read
            else {
                panic!("expected a layout, got {read:?}")
            };
            assert_eq!((sent, can_add_virtual), (monitors.clone(), ready));
            assert_eq!(vdd_unavailable_reason, None);
            // A request that comes all the same is refused, and not as a full driver.
            assert_eq!(shared.can_perform_vdd(Some(1), true, None), ready);
        }

        sup.abort();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn desktop_supervisor_with_primed_inventory_emits_single_initial_barrier() {
        let (mut shared, dir) = clipboard_fixture();
        shared.extensions.extend([
            EXT_DESKTOP_STATE.into(),
            EXT_MULTI_MONITOR_STREAM.into(),
            EXT_VIRTUAL_DISPLAY.into(),
        ]);
        let mut opts = shared.options();
        opts.allow_remote_vdd_control = true;
        shared.worker_state.set_options(opts);
        let shared = Arc::new(shared);
        let monitors = sample_monitors();
        let initial = SessionSnapshot::initial(monitors.clone(), false);
        let (snapshot_tx, _snapshot_rx) = watch::channel(Arc::new(initial));
        let (_layouts_tx, layouts_rx) = watch::channel(monitors.clone());
        let (_inventory_tx, inventory_rx) = watch::channel(Some(VirtualDisplayStatus {
            detected: true,
            driver_name: Some("TailnetDesk VDD".into()),
            display_count: monitors.len() as u32,
            headless_detected: false,
            install_guide_url: String::new(),
            install_guidance_url: String::new(),
            physical_count: monitors.len() as u32,
            virtual_count: 0,
            driver_state: "ready".into(),
            can_add: true,
            add_unavailable_reason: None,
            virtual_duplicated: false,
            can_remove: false,
            managed_monitor_ids: vec![],
            presets: vec![],
        }));
        let (responses_tx, mut responses_rx) = mpsc::channel(16);
        let input =
            InputActor::spawn(false, shared.scope_held.clone(), shared.privacy.clone()).unwrap();

        let sup = tokio::spawn({
            let shared = shared.clone();
            let snapshot_tx = snapshot_tx.clone();
            async move {
                run_desktop_supervisor(
                    shared,
                    input,
                    responses_tx,
                    snapshot_tx,
                    layouts_rx,
                    inventory_rx,
                )
                .await
            }
        });

        let mut msgs = Vec::new();
        for _ in 0..3 {
            msgs.push(
                timeout(Duration::from_secs(2), responses_rx.recv())
                    .await
                    .unwrap()
                    .unwrap(),
            );
        }
        assert!(matches!(
            msgs[1],
            WireMessage::MonitorLayoutChanged {
                epoch: 1,
                can_add_virtual: true,
                vdd_unavailable_reason: None,
                ..
            }
        ));
        shared.ack_epoch(1, DesktopKind::Default, false);
        // No second barrier should fire over subsequent supervisor ticks.
        assert!(
            timeout(Duration::from_millis(350), responses_rx.recv())
                .await
                .is_err(),
            "primed inventory must eliminate spurious epoch=2 barrier"
        );
        assert_eq!(shared.display_epoch(), 1);
        sup.abort();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn clipboard_watcher_exit_degrades_cleanly_instead_of_ending_session() {
        // When the inner clipboard watcher exits immediately (e.g. clipboard OS thread
        // terminated), `run_clipboard_watcher_with` must remain pending so `run_active_session`
        // does not exit with Ok(()) and wipe SessionResume.
        let res = timeout(
            Duration::from_millis(80),
            run_clipboard_watcher_with(async {}),
        )
        .await;
        assert!(
            res.is_err(),
            "clipboard watcher exit must degrade to pending instead of resolving"
        );
    }

    #[test]
    fn initial_desktop_state_session_starts_held_while_legacy_stays_unheld() {
        let (base, dir) = clipboard_fixture();
        // Legacy peer (no EXT_DESKTOP_STATE) must remain unheld for v1.1.0 compatibility.
        assert!(!base.is_held());

        let modern = SessionShared::new(
            "sess-modern".into(),
            base.peer.clone(),
            vec![EXT_DESKTOP_STATE.into(), EXT_MULTI_MONITOR_STREAM.into()],
            false,
            base.worker_state.clone(),
            Arc::default(),
        );
        assert!(
            modern.is_held(),
            "EXT_DESKTOP_STATE session must start held until initial epoch=1 barrier ACK"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn desktop_supervisor_publishes_snapshot_before_sending_state_barrier() {
        let (mut shared, dir) = clipboard_fixture();
        shared.extensions.extend([
            EXT_DESKTOP_STATE.into(),
            EXT_MULTI_MONITOR_STREAM.into(),
            EXT_VIRTUAL_DISPLAY.into(),
        ]);
        let shared = Arc::new(shared);
        let monitors = sample_monitors();
        let initial = SessionSnapshot::initial(monitors.clone(), false);
        let (snapshot_tx, snapshot_rx) = watch::channel(Arc::new(initial));
        let (_layouts_tx, layouts_rx) = watch::channel(monitors.clone());
        let (_inventory_tx, inventory_rx) = watch::channel(None::<VirtualDisplayStatus>);
        // Capacity 2 holds DesktopStateChanged(1) + MonitorLayoutChanged(1), causing the
        // supervisor to block on responses.send(StateBarrier(1)). Snapshot MUST already be
        // updated to epoch=1 BEFORE StateBarrier(1) is queued.
        let (responses_tx, mut responses_rx) = mpsc::channel(2);
        let responses_probe = responses_tx.clone();
        let input =
            InputActor::spawn(false, shared.scope_held.clone(), shared.privacy.clone()).unwrap();

        let sup = tokio::spawn({
            let shared = shared.clone();
            let snapshot_tx = snapshot_tx.clone();
            async move {
                run_desktop_supervisor(
                    shared,
                    input,
                    responses_tx,
                    snapshot_tx,
                    layouts_rx,
                    inventory_rx,
                )
                .await
            }
        });

        // Wait until DesktopStateChanged(1) + MonitorLayoutChanged(1) fill the channel
        // and the supervisor advances to StateBarrier(1) (blocked on capacity=0).
        let deadline = Instant::now() + Duration::from_secs(2);
        while responses_probe.capacity() > 0 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(responses_probe.capacity(), 0);
        tokio::time::sleep(Duration::from_millis(20)).await;
        // Before StateBarrier(1) can even enter the channel, snapshot MUST already be epoch 1.
        assert_eq!(
            snapshot_rx.borrow().epoch,
            1,
            "snapshot must be updated to epoch=1 BEFORE StateBarrier(1) is queued so immediate AckState(1) never races"
        );

        let msg0 = timeout(Duration::from_secs(2), responses_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            msg0,
            WireMessage::DesktopStateChanged { epoch: 1, .. }
        ));
        let msg1 = timeout(Duration::from_secs(2), responses_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            msg1,
            WireMessage::MonitorLayoutChanged { epoch: 1, .. }
        ));
        let msg2 = timeout(Duration::from_secs(2), responses_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(msg2, WireMessage::StateBarrier { epoch: 1 }));
        shared.ack_epoch(snapshot_rx.borrow().epoch, DesktopKind::Default, false);
        assert!(!shared.is_held());

        sup.abort();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn input_inject_failure_counter_tracks_and_rate_limits_without_sensitive_payload() {
        let (shared, dir) = clipboard_fixture();
        assert_eq!(shared.input_inject_failures(), 0);
        assert!(should_log_input_failure(1));
        assert!(!should_log_input_failure(2));
        assert!(should_log_input_failure(10));
        assert!(!should_log_input_failure(11));
        assert!(should_log_input_failure(50));
        assert!(should_log_input_failure(100));
        assert_eq!(
            input_event_kind(&InputEvent::MouseMove {
                monitor_id: 0,
                norm_x: 0.5,
                norm_y: 0.5,
            }),
            "mouse_move"
        );
        assert_eq!(
            input_event_kind(&InputEvent::UnicodeChar {
                ch: 's',
                pressed: true,
            }),
            "unicode_char"
        );
        for expected in 1..=52 {
            assert_eq!(
                shared.record_input_inject_failure("mouse_move", "desktop switched"),
                expected
            );
        }
        assert_eq!(shared.input_inject_failures(), 52);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_clipboard_request_is_refused_at_once_while_nothing_may_be_shared() {
        // During a layout change, and on a desktop whose clipboard is never shared.
        for desktop in [DesktopKind::Default, DesktopKind::Winlogon] {
            let (mut session, dir) = clipboard_fixture();
            session.extensions.push(EXT_DESKTOP_STATE.into());
            session.inner.lock().unwrap().desktop_held = desktop == DesktopKind::Default;
            let shared = Arc::new(session);
            let input = InputActor::spawn(false, shared.scope_held.clone(), shared.privacy.clone())
                .unwrap();
            let mut layout = SessionSnapshot::initial(sample_monitors(), false);
            layout.desktop = desktop;
            let mut stream = Vec::new();
            for command in [
                ControlCommand::RequestClipboard,
                ControlCommand::Disconnect {
                    reason: "done".into(),
                },
            ] {
                stream.extend(encode_wire_message(&WireMessage::SessionControl(command)).unwrap());
            }
            let (_snapshot, snapshot) = watch::channel(Arc::new(layout));
            let (tx, mut replies) = mpsc::channel(4);
            let (worker, _jobs) = super::super::clipboard::HeldJobs::worker(&shared);
            read_session_controls(
                &mut stream.as_slice(),
                shared.clone(),
                mpsc::channel(4).0,
                input,
                tx,
                snapshot,
                Arc::new(worker),
                mpsc::channel(2).0,
                super::super::video::CaptureRefresh::for_test(),
            )
            .await
            .unwrap();
            assert_eq!(
                shared.refusals.take(),
                Some(clipboard_answer::message(clipboard_answer::REFUSED))
            );
            assert!(shared.refusals.take().is_none() && replies.try_recv().is_err());
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_request_read_before_a_new_layout_is_acknowledged_belongs_to_the_old_one() {
        // The last two acknowledge a layout before they ask, while the desktop is not the one
        // that the layout is for. Only the ACK of the current layout counts.
        for (told, ack, expected) in [
            (false, None, 2),
            (true, None, 0),
            (true, Some(2), 2),
            (true, Some(3), 0),
        ] {
            let (mut session, dir) = clipboard_fixture();
            session
                .extensions
                .extend([EXT_DESKTOP_STATE, EXT_MULTI_MONITOR_STREAM].map(str::to_owned));
            let shared = Arc::new(session);
            let change = |epoch| {
                let policy = Default::default();
                shared.apply_transition(epoch, DesktopKind::Default, false, false, true, policy);
            };
            change(1);
            shared.ack_epoch(1, DesktopKind::Default, false);
            change(2);
            if ack.is_some() {
                let policy = Default::default();
                shared.apply_transition(2, DesktopKind::Winlogon, true, false, true, policy);
                shared.refusals.telling_layout(2);
            }
            let input = InputActor::spawn(false, shared.scope_held.clone(), shared.privacy.clone())
                .unwrap();
            let mut layout = SessionSnapshot::initial(sample_monitors(), false);
            layout.epoch = 2;
            if ack.is_some() {
                layout.desktop = DesktopKind::Winlogon;
                layout.allow_uac = true;
            }
            let mut stream = Vec::new();
            if let Some(epoch) = ack {
                stream.extend(encode_wire_message(&WireMessage::AckState { epoch }).unwrap());
            }
            for command in [
                ControlCommand::RequestClipboard,
                ControlCommand::SetActiveMonitors {
                    monitor_ids: vec![0, 1],
                },
                ControlCommand::Disconnect {
                    reason: "done".into(),
                },
            ] {
                stream.extend(encode_wire_message(&WireMessage::SessionControl(command)).unwrap());
            }
            let (_snapshot, snapshot) = watch::channel(Arc::new(layout));
            let (worker, _jobs) = super::super::clipboard::HeldJobs::worker(&shared);
            read_session_controls(
                &mut stream.as_slice(),
                shared.clone(),
                mpsc::channel(4).0,
                input,
                mpsc::channel(4).0,
                snapshot,
                Arc::new(worker),
                mpsc::channel(2).0,
                super::super::video::CaptureRefresh::for_test(),
            )
            .await
            .unwrap();
            // The viewer forgets both requests when it learns of the layout.
            if told {
                shared.refusals.telling_layout(2);
            }
            assert!(shared.is_held(), "the ACK alone must not resume anything");
            let answers = std::iter::from_fn(|| shared.refusals.take()).count();
            assert_eq!(answers, expected, "{told} {ack:?}");
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_monitor_change_that_arrives_during_a_pause_is_answered_once() {
        let (mut session, dir) = clipboard_fixture();
        session
            .extensions
            .extend([EXT_DESKTOP_STATE, EXT_MULTI_MONITOR_STREAM].map(str::to_owned));
        session.inner.lock().unwrap().desktop_held = false;
        let shared = Arc::new(session);
        assert!(!shared.is_held());
        shared.privacy.set(true);
        let input =
            InputActor::spawn(false, shared.scope_held.clone(), shared.privacy.clone()).unwrap();
        let layout = SessionSnapshot::initial(sample_monitors(), false);
        let shown = layout.active_ids.clone();
        let quality = ControlCommand::SetQuality {
            profile: tailnet_desk_protocol::QualityProfile::SharpText,
            target_fps: 24,
        };
        let mut stream = Vec::new();
        for command in [
            quality.clone(),
            ControlCommand::SetViewOnly { view_only: false },
            ControlCommand::SetActiveMonitors {
                monitor_ids: vec![0, 1],
            },
            ControlCommand::Disconnect {
                reason: "done".into(),
            },
        ] {
            stream.extend(encode_wire_message(&WireMessage::SessionControl(command)).unwrap());
        }
        let (_snapshot, snapshot) = watch::channel(Arc::new(layout));
        let (tx, mut replies) = mpsc::channel(4);
        let (ctl, mut commands) = mpsc::channel(4);
        let (worker, _jobs) = super::super::clipboard::HeldJobs::worker(&shared);
        read_session_controls(
            &mut stream.as_slice(),
            shared.clone(),
            ctl,
            input,
            tx,
            snapshot,
            Arc::new(worker),
            mpsc::channel(2).0,
            super::super::video::CaptureRefresh::for_test(),
        )
        .await
        .unwrap();
        assert_eq!(
            shared.refusals.take(),
            Some(WireMessage::ActiveMonitors {
                monitor_ids: shown,
                cause: MonitorChangeCause::Rejected,
                code: Some(ErrorCode::Unauthorized),
            })
        );
        assert!(shared.refusals.take().is_none() && replies.try_recv().is_err());
        assert_eq!(commands.try_recv().ok().map(|c| c.command), Some(quality));
        assert!(shared.privacy.paused());
        // The capture side answers what it gets, so it must not see this one.
        assert!(commands.try_recv().is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn set_quality_is_accepted_while_desktop_held_while_input_and_monitors_stay_gated() {
        use tailnet_desk_protocol::QualityProfile;

        let (mut session, dir) = clipboard_fixture();
        session
            .extensions
            .extend([EXT_DESKTOP_STATE, EXT_MULTI_MONITOR_STREAM].map(str::to_owned));
        session.inner.lock().unwrap().desktop_held = true;
        let shared = Arc::new(session);
        assert!(
            shared.is_held(),
            "precondition: session must start desktop_held=true"
        );

        let (input_tx, mut input_jobs) = mpsc::channel(1);
        let input = InputActor {
            tx: input_tx,
            allow_uac: Arc::default(),
            paste_keys: PasteKeys::default(),
        };
        let layout = Arc::new(SessionSnapshot::initial(sample_monitors(), false));
        let mut stream = Vec::new();
        for msg in [
            WireMessage::SessionControl(ControlCommand::SetQuality {
                profile: QualityProfile::SharpText,
                target_fps: 30,
            }),
            WireMessage::Input(InputEvent::UnicodeChar {
                ch: 'A',
                pressed: true,
            }),
            WireMessage::SessionControl(ControlCommand::SetActiveMonitors {
                monitor_ids: vec![0, 1],
            }),
            WireMessage::SessionControl(ControlCommand::Disconnect {
                reason: "done".into(),
            }),
        ] {
            stream.extend(encode_wire_message(&msg).unwrap());
        }
        let (_snapshot, snapshot) = watch::channel(layout);
        let (tx, mut replies) = mpsc::channel(16);
        let (ctl, mut commands) = mpsc::channel(4);
        let (vdd, _vdd_rx) = mpsc::channel(2);
        let (worker, _jobs) = super::super::clipboard::HeldJobs::worker(&shared);
        let mut reader = stream.as_slice();
        let read = read_session_controls(
            &mut reader,
            shared.clone(),
            ctl,
            input,
            tx,
            snapshot,
            Arc::new(worker),
            vdd,
            super::super::video::CaptureRefresh::for_test(),
        );
        // Fail immediately even if a stray injection is waiting for a reply.
        let (result, ()) = tokio::join!(read, async {
            assert!(
                input_jobs.recv().await.is_none(),
                "held input reached the actor"
            );
        });
        result.unwrap();

        assert_eq!(
            commands.try_recv().ok().map(|c| c.command),
            Some(ControlCommand::SetQuality {
                profile: QualityProfile::SharpText,
                target_fps: 30,
            }),
            "SetQuality must be forwarded to CaptureLoop even while desktop_held=true"
        );
        assert!(
            commands.try_recv().is_err(),
            "SetActiveMonitors must stay gated while desktop_held=true"
        );
        assert!(matches!(
            shared.refusals.take(),
            Some(WireMessage::ActiveMonitors {
                cause: MonitorChangeCause::Rejected,
                ..
            })
        ));
        assert!(replies.try_recv().is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn view_only_session_cannot_share_or_pull_host_clipboard_even_when_enabled() {
        // Fresh default has share_clipboard_to_viewer == false.
        let (fresh, fresh_dir) = clipboard_fixture_with_desktop_state(false, false);
        assert!(!fresh.options().share_clipboard_to_viewer);
        assert_eq!(fresh.clipboard_watch_epoch(), None);
        assert!(!fresh.allows_clipboard_send(fresh.clipboard_epoch()));
        let _ = std::fs::remove_dir_all(fresh_dir);

        // Even when share_clipboard_to_viewer == true, a view-only peer cannot read clipboard.
        let (shared, dir) = clipboard_fixture();
        assert!(shared.options().share_clipboard_to_viewer);
        let ep0 = shared.clipboard_epoch();
        assert_eq!(shared.clipboard_watch_epoch(), Some(ep0));
        assert!(shared.allows_clipboard_send(ep0));

        // Seed a baseline, then downgrade mid-session to view_only.
        shared.inner.lock().unwrap().clipboard_baseline = Some((ep0, 77));
        assert!(shared.set_view_only(true));
        let ep1 = shared.clipboard_epoch();
        assert!(ep1 > ep0, "view-only downgrade must revoke clipboard epoch");
        assert_eq!(shared.take_clipboard_baseline(ep0), None);
        assert_eq!(shared.take_clipboard_baseline(ep1), None);
        assert_eq!(shared.clipboard_watch_epoch(), None);
        assert!(!shared.allows_clipboard_send(ep0));
        assert!(!shared.allows_clipboard_send(ep1));
        assert!(!shared.allows_clipboard_receive(ep1));

        // RequestClipboard from a view-only peer is immediately refused without queuing a read.
        let shared = Arc::new(shared);
        let input =
            InputActor::spawn(false, shared.scope_held.clone(), shared.privacy.clone()).unwrap();
        let layout = SessionSnapshot::initial(sample_monitors(), false);
        let mut stream = Vec::new();
        for command in [
            ControlCommand::RequestClipboard,
            ControlCommand::Disconnect {
                reason: "done".into(),
            },
        ] {
            stream.extend(encode_wire_message(&WireMessage::SessionControl(command)).unwrap());
        }
        let (_snapshot, snapshot) = watch::channel(Arc::new(layout));
        let (tx, _replies) = mpsc::channel(4);
        let (worker, _jobs) = super::super::clipboard::HeldJobs::worker(&shared);
        read_session_controls(
            &mut stream.as_slice(),
            shared.clone(),
            mpsc::channel(4).0,
            input,
            tx,
            snapshot,
            Arc::new(worker),
            mpsc::channel(2).0,
            super::super::video::CaptureRefresh::for_test(),
        )
        .await
        .unwrap();
        assert_eq!(
            shared.refusals.take(),
            Some(clipboard_answer::message(clipboard_answer::REFUSED))
        );

        // View-only session constructed from scratch also never receives clipboard.
        let view_only_initial = SessionShared::new(
            "sess-vo-clip".into(),
            shared.peer.clone(),
            vec![EXT_CLIPBOARD_SYNC.into(), EXT_CLIPBOARD_IMAGE.into()],
            true,
            shared.worker_state.clone(),
            Arc::default(),
        );
        assert_eq!(view_only_initial.clipboard_watch_epoch(), None);
        assert!(!view_only_initial.allows_clipboard_send(view_only_initial.clipboard_epoch()));
        assert!(!view_only_initial.allows_clipboard_receive(view_only_initial.clipboard_epoch()));

        // A view_only_capped session is also hard-blocked even with share_clipboard_to_viewer == true.
        let capped = SessionShared::new(
            "sess-vo-cap".into(),
            shared.peer.clone(),
            vec![EXT_CLIPBOARD_SYNC.into(), EXT_CLIPBOARD_IMAGE.into()],
            false,
            shared.worker_state.clone(),
            Arc::default(),
        )
        .with_access_limits(false, true);
        assert_eq!(capped.clipboard_watch_epoch(), None);
        assert!(!capped.allows_clipboard_send(capped.clipboard_epoch()));
        assert!(!capped.allows_clipboard_receive(capped.clipboard_epoch()));

        let _ = std::fs::remove_dir_all(dir);
    }
}

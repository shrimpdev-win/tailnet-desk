//! Active host session loops: desktop/UAC supervisor, dedicated input thread,
//! control reader, VDD management, and peer re-verification.
use super::{
    clipboard::{watch_clipboard, ClipboardWorker, OutboundClipBatch, QueueError},
    files::{handle_file_offer, FileTransferRegistry, IncomingOffer},
    video::{
        spawn_capture_thread, video_channel, write_session_packets, CaptureParams, VideoBridge,
    },
    WorkerState,
};
use crate::{query_active_input_desktop, send_sas, store};
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tailnet_desk_capture::{
    probe_display_inventory, vdd_control, MultiMonitorCaptureManager, VirtualDisplayStatus,
};
use tailnet_desk_input::{
    ClipboardImageData, ClipboardPayload, InputInjector, PendingReleaseQueue, VirtualDesktopBounds,
    Win32InputInjector,
};
use tailnet_desk_protocol::{
    decode_frame_header_with_flags, decode_pre_auth_wire_message, decode_wire_message,
    encode_wire_message, is_clipboard_image_frame, is_forbidden_key_chord, Capability,
    ClipboardImageAssembler, ControlCommand, DesktopKind, DisplayAvailability, ErrorCode,
    FrameHeader, FrameKind, InputEvent, KeyChordStep, MonitorChangeCause, MonitorInfo,
    ProtocolError, ServiceHostOptions, ServiceHostSession, WireMessage, EXT_CLIPBOARD_IMAGE,
    EXT_CLIPBOARD_SYNC, EXT_DESKTOP_STATE, EXT_FILE_TRANSFER, EXT_MULTI_MONITOR_STREAM,
    EXT_QUICK_ACTION_CHORD, EXT_VIRTUAL_DISPLAY, FRAME_FLAG_MONITOR_TAGGED, FRAME_HEADER_LEN,
    MAX_CLIPBOARD_TEXT_WIRE_BYTES, MAX_PRE_AUTH_PAYLOAD_BYTES,
};
use tailnet_desk_tailnet::{
    CliTailscaleClient, TailnetError, TailnetTlsStream, TailscaleClient, VerifiedPeer,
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

pub(super) fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub(super) fn is_transient_error(error: &str) -> bool {
    matches!(
        error,
        "Connection closed"
            | "Truncated frame"
            | "Send failed"
            | "Send timeout"
            | "Heartbeat lost"
            | "Peer verification unavailable"
            | "Frame timeout"
            | "Frame send failed"
    )
}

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
        .map_err(|_| "Connection closed".to_owned())?;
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
) -> Result<Packet, String> {
    if size == 0 || size > limit {
        return Err("Invalid frame".into());
    }
    let mut bytes = vec![0; FRAME_HEADER_LEN + size];
    bytes[..FRAME_HEADER_LEN].copy_from_slice(&raw);
    let mut packet = Packet::new(bytes);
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

pub(super) async fn read_packet(
    reader: &mut (impl AsyncRead + Unpin),
    limit: usize,
) -> Result<Packet, String> {
    let raw = read_raw_header(reader).await?;
    let header = parse_header(raw).map_err(|_| "Invalid frame".to_owned())?;
    read_body(reader, raw, header.payload_len as usize, limit).await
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
            .map_err(|_| "Truncated frame".to_owned())?;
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
    read_body(reader, raw, size, limit)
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
    .map_err(|_| "Send timeout".to_owned())?
    .map_err(|_| "Send failed".to_owned())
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

pub(crate) fn vdd_unavailable_reason(
    driver: &str,
    allowed: bool,
    can_manage: bool,
    slots: usize,
) -> Option<&'static str> {
    match driver {
        "notInstalled" => Some("notInstalled"),
        "restartRequired" => Some("restartRequired"),
        "ready" if !allowed => Some("policyDisabled"),
        "ready" if !can_manage || slots >= 4 => Some("noFreeSlot"),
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
        status.can_manage,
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
    let permit = allowed && status.can_manage;
    VddPermissions {
        reason,
        add: reason.is_none(),
        remove: permit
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
        messages.push(WireMessage::MonitorLayoutChanged {
            epoch: next.epoch,
            monitors: next.monitors.clone(),
            active_ids: next.active_ids.clone(),
            availability: if next.active_ids.is_empty() {
                DisplayAvailability::WaitingDisplay
            } else {
                DisplayAvailability::Ready
            },
            managed_ids: policy.managed.clone(),
            can_add_virtual: policy.add,
            can_remove_virtual: policy.remove,
            vdd_unavailable_reason: policy.reason.map(str::to_owned),
        });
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
    uac_control_active: bool,
    vdd_permissions: VddPermissions,
}

pub(super) struct SessionShared {
    pub(super) session_id: String,
    pub(super) peer: VerifiedPeer,
    pub(super) extensions: Vec<String>,
    worker_state: Arc<WorkerState>,
    pub(super) scope_held: Arc<AtomicBool>,
    pub(super) privacy: Arc<super::display::PrivacyGate>,
    pub(super) ended: AtomicBool,
    inner: Mutex<SessionMutable>,
    pub(super) clipboard_ready: tokio::sync::Notify,
    pub(super) temporary_vdd: super::TempVddList,
    devices: store::DeviceSession,
    remember_offer: Mutex<Option<store::RememberOffer>>,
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
        let privacy = temporary_vdd
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .display
            .privacy
            .clone();
        Self {
            privacy,
            ended: AtomicBool::new(false),
            session_id,
            peer,
            extensions,
            worker_state,
            scope_held: Arc::default(),
            clipboard_ready: tokio::sync::Notify::new(),
            inner: Mutex::new(SessionMutable {
                view_only,
                active_desktop: DesktopKind::Default,
                display_epoch: 0,
                desktop_held: false,
                uac_control_active: false,
                vdd_permissions: VddPermissions::default(),
            }),
            temporary_vdd,
            devices: store::DeviceSession::default(),
            remember_offer: Mutex::new(None),
        }
    }

    pub(super) fn with_devices(
        mut self,
        devices: store::DeviceSession,
        offer: Option<store::RememberOffer>,
    ) -> Self {
        self.devices = devices;
        self.remember_offer = Mutex::new(offer);
        self
    }

    pub(super) fn has_ext(&self, ext: &str) -> bool {
        self.extensions.iter().any(|e| e == ext)
    }

    pub(super) fn options(&self) -> ServiceHostOptions {
        self.worker_state.options()
    }

    pub(super) fn allows_uac_control(&self) -> bool {
        !self.is_view_only() && self.worker_state.allows_uac_control()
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

    pub(super) fn set_view_only(&self, view_only: bool) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.view_only != view_only {
            self.privacy.invalidate_clipboard();
        }
        inner.view_only = view_only;
        if view_only {
            inner.uac_control_active = false;
        }
        let summary = self.build_summary_locked(&inner);
        drop(inner);
        if view_only {
            self.temporary_vdd
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .display
                .disable("viewOnly");
            self.cancel_all_file_transfers();
        }
        self.worker_state.update_session_summary(summary);
        self.worker_state
            .update_resume_view_only(&self.session_id, view_only);
        self.worker_state
            .enforce_active_scope(super::ScopeCheck::Ready, false);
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
            self.temporary_vdd
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .display
                .disable("secureDesktop");
            // Retire queued clipboard jobs even if this peer has no desktopState.
            self.privacy.invalidate_clipboard();
            self.cancel_all_file_transfers();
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

    pub(super) fn display_epoch(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .display_epoch
    }

    pub(super) fn ack_epoch(&self, epoch: u64, desktop: DesktopKind, allow_uac: bool) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !self.scope_held()
            && inner.display_epoch == epoch
            && inner.active_desktop == desktop
            && is_desktop_controllable(desktop, allow_uac)
        {
            let resume = inner.desktop_held;
            inner.desktop_held = false;
            if resume {
                self.clipboard_ready.notify_one();
            }
            inner.uac_control_active =
                !inner.view_only && desktop == DesktopKind::Winlogon && allow_uac;
            let summary = self.build_summary_locked(&inner);
            drop(inner);
            self.worker_state.update_session_summary(summary);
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
        if held || boundary {
            inner.desktop_held = true;
        }
        // Layout-only barriers pause I/O but do not change clipboard authority.
        let revoke = initial || switched || held || desktop != DesktopKind::Default;
        if revoke {
            self.privacy.invalidate_clipboard();
        }
        inner.uac_control_active =
            !held && !inner.view_only && desktop == DesktopKind::Winlogon && allow_uac;
        inner.vdd_permissions = policy;
        let summary = self.build_summary_locked(&inner);
        drop(inner);
        if revoke {
            self.cancel_all_file_transfers();
        }
        self.worker_state.update_session_summary(summary);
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
        if self.is_held() {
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

    // Sample eligibility and the temporary ACK pause under the same lock.
    pub(super) fn clipboard_watch_state(&self) -> (Option<u64>, bool, u64) {
        let enabled = self.shares_clipboard();
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let eligible =
            enabled && !self.privacy.paused() && inner.active_desktop == DesktopKind::Default;
        (
            eligible.then_some(self.clipboard_epoch()),
            inner.desktop_held || self.scope_held(),
            inner.display_epoch,
        )
    }

    fn shares_clipboard(&self) -> bool {
        self.options().share_clipboard_to_viewer && self.has_ext(EXT_CLIPBOARD_SYNC)
    }

    pub(super) fn allows_clipboard_send(&self, expected_epoch: u64) -> bool {
        self.clipboard_watch_epoch() == Some(expected_epoch)
    }

    pub(super) fn allows_clipboard_receive(&self, expected_epoch: u64) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        !inner.view_only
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
            host_curtain_active: self
                .temporary_vdd
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .display
                .active(),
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
    SetEpoch {
        epoch: u64,
        reply: oneshot::Sender<bool>,
    },
}

#[derive(Clone)]
pub(super) struct InputActor {
    tx: mpsc::Sender<InputJob>,
    allow_uac: Arc<AtomicBool>,
}

impl InputActor {
    fn spawn(
        allow_uac: bool,
        scope_held: Arc<AtomicBool>,
        privacy: Arc<super::display::PrivacyGate>,
    ) -> Result<Self, String> {
        Self::spawn_with(allow_uac, |mut rx, live_policy| {
            let builder = thread::Builder::new().name("svc-host-input".into());
            builder.spawn(move || {
                let queue = PendingReleaseQueue::new();
                queue.set_desktop_epoch(0);
                let mut injector =
                    Win32InputInjector::with_secure_desktop(queue.clone(), allow_uac);
                // A queued chord and its partial-insertion cleanup must never inherit UAC policy.
                let action_queue = PendingReleaseQueue::new();
                let mut actions = Win32InputInjector::with_release_queue(action_queue.clone());
                let mut current_allow = allow_uac;
                let mut current_epoch = 0;
                let mut generation = privacy.generation();
                while let Some(job) = rx.blocking_recv() {
                    // A policy revocation cannot be queued behind pending input.
                    let next = live_policy.load(Ordering::Acquire);
                    if next != current_allow {
                        let _ = injector.release_all_stuck_keys();
                        current_allow = next;
                        injector = Win32InputInjector::with_secure_desktop(queue.clone(), next);
                    }
                    match job {
                        InputJob::Inject {
                            event,
                            snapshot,
                            bounds,
                            reply,
                        } => {
                            let res = if !privacy.permits(generation)
                                || scope_held.load(Ordering::Acquire)
                                || snapshot.epoch != current_epoch
                            {
                                Err("Input layout changed".into())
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
                            let _ = reply.send(res);
                        }
                        InputJob::ReleaseAll { reply } => {
                            generation = privacy.generation();
                            let cleanup = actions.release_all_stuck_keys();
                            let res = injector
                                .release_all_stuck_keys()
                                .and_then(|count| cleanup.map(|released| count + released))
                                .map_err(|e| e.to_string());
                            let _ = reply.send(res);
                        }
                        InputJob::SetEpoch { epoch, reply } => {
                            let _ = actions.release_all_stuck_keys();
                            action_queue.set_desktop_epoch(epoch);
                            let _ = injector.release_all_stuck_keys();
                            queue.set_desktop_epoch(epoch);
                            current_epoch = epoch;
                            let _ = reply.send(queue.is_empty() && action_queue.is_empty());
                        }
                    }
                }
                let _ = actions.release_all_stuck_keys();
                let _ = injector.release_all_stuck_keys();
                // Drop retries pending releases, so finish both injectors before detaching.
                drop(actions);
                drop(injector);
                let _ = tailnet_desk_input::release_thread_desktop();
            })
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

    async fn release_all(&self) -> Result<usize, String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(InputJob::ReleaseAll { reply })
            .await
            .map_err(|_| "Input ended".to_owned())?;
        rx.await.unwrap_or_else(|_| Err("Input ended".into()))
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
        if !matches!(
            result.as_ref().err().map(String::as_str),
            Some("notInstalled" | "enumerationError" | "busy" | "timeout" | "displayUnavailable")
        ) {
            self.0 = 0;
        }
    }
}

fn remember_temporary_display(shared: &SessionShared, id: u32, cleanup: bool) {
    if !cleanup {
        return;
    }
    let accepted = shared
        .temporary_vdd
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .register(id);
    if !accepted {
        cleanup_temporary_vdd(vec![id]);
    }
}

fn vdd_error_code(message: &str) -> String {
    let lower = message.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|word| lower.contains(word));
    let code = if has(&["not installed", "notinstalled"]) {
        "notInstalled"
    } else if has(&["restart", "reboot"]) {
        "restartRequired"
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
    refresh: super::video::CaptureRefresh,
    mut requests: mpsc::Receiver<VddRequest>,
    inventory: watch::Sender<Option<VirtualDisplayStatus>>,
    responses: mpsc::Sender<WireMessage>,
) -> Result<(), String> {
    let mut auto = HeadlessAuto::new(initial_headless);
    let mut tick = tokio::time::interval(Duration::from_secs(3));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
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
            let cleanup = shared_c.options().cleanup_temp_vdd_on_disconnect;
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
                let added = if desktop == DesktopKind::Winlogon {
                    vdd_control::add_virtual_monitor_secure(1920, 1080, 60)
                } else {
                    vdd_control::add_virtual_monitor(1920, 1080, 60)
                }
                .map(|m| Some(m.id))
                .map_err(|e| vdd_error_code(&e.to_string()));
                auto.complete(&added);
                if let Ok(Some(mid)) = added {
                    refresh.request();
                    remember_temporary_display(&shared_c, mid, cleanup);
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
            if !allowed || query_active_input_desktop().ok() != Some(DesktopKind::Default) {
                return (Err("displayUnavailable".into()), Some(probed), auto);
            }
            let applied = match r.op {
                VddOp::Add {
                    width,
                    height,
                    refresh_hz,
                } => vdd_control::add_virtual_monitor(width, height, refresh_hz)
                    .map(|m| Some(m.id))
                    .map_err(|e| vdd_error_code(&e.to_string())),
                VddOp::Remove { monitor_id } => vdd_control::remove_virtual_monitor(monitor_id)
                    .map(|()| None)
                    .map_err(|e| vdd_error_code(&e.to_string())),
            };
            if applied.is_ok() {
                refresh.request();
            }
            if let Ok(Some(mid)) = applied {
                auto.complete(&applied);
                remember_temporary_display(&shared_c, mid, cleanup);
            } else if let (Ok(None), VddOp::Remove { monitor_id }) = (&applied, r.op) {
                shared_c
                    .temporary_vdd
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .ids
                    .retain(|id| *id != monitor_id);
            }
            (applied, Some(probe_display_inventory()), auto)
        })
        .await?;
        auto = next_auto;
        if req_id.is_none() && result.is_err() {
            // Allow a timed-out hotplug to settle before the next probe.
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
        let layout_changed = dynamic
            && !held
            && (!announced_initial
                || force_layout
                || monitors != old.monitors
                || prev_policy != policy
                || desktop_changed);

        if !desktop_changed && !layout_changed && announced_initial {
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

        if layout_changed {
            shared
                .temporary_vdd
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .display
                .update_layout(&plan.next.monitors);
        }
        for msg in plan.messages {
            if matches!(msg, WireMessage::StateBarrier { .. }) {
                last_barrier = Instant::now();
            }
            responses
                .send(msg)
                .await
                .map_err(|_| "Session ended".to_owned())?;
        }

        if !plan.held {
            snapshot.send_replace(Arc::new(plan.next));
        }
        prev_policy = policy;
        announced_initial = true;
    }
}

async fn read_control_frame(
    reader: &mut (impl AsyncRead + Unpin),
    input: &InputActor,
    last: Instant,
    released: &mut bool,
) -> Result<SessionPacket, String> {
    let frame = read_session_packet(reader, MAX_CONTROL_READ_BYTES);
    tokio::pin!(frame);
    if !*released {
        let soft = last + HOST_SOFT_IDLE;
        if Instant::now() < soft {
            if let Ok(result) = timeout_at(soft, &mut frame).await {
                return result;
            }
        }
        let _ = input.release_all().await;
        *released = true;
    }
    let hard = last + HOST_IDLE;
    if Instant::now() >= hard {
        return Err("Heartbeat lost".into());
    }
    timeout_at(hard, frame)
        .await
        .map_err(|_| "Heartbeat lost".to_owned())?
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

async fn report_clipboard_admission(
    result: Result<(), QueueError>,
    responses: &mpsc::Sender<WireMessage>,
) -> Result<(), String> {
    match result {
        Ok(()) => Ok(()),
        Err(QueueError::Closed) => Err("Clipboard worker stopped".into()),
        Err(QueueError::Full) => responses
            .send(WireMessage::Error {
                code: ErrorCode::RateLimited,
                message: "Clipboard busy".into(),
            })
            .await
            .map_err(|_| "Session ended".to_owned()),
    }
}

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
    ctl: &mpsc::Sender<ControlCommand>,
    refresh: &super::video::CaptureRefresh,
    command: ControlCommand,
) -> Result<(), String> {
    // Preserve ordered monitor acknowledgements and the latest quality setting.
    // Wake a parked consumer before awaiting capacity, and again after enqueue.
    if ctl.capacity() == 0 {
        refresh.wake();
    }
    ctl.send(command)
        .await
        .map_err(|_| "Capture stopped".to_owned())?;
    refresh.wake();
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn read_session_controls(
    reader: &mut (impl AsyncRead + Unpin),
    shared: Arc<SessionShared>,
    ctl: mpsc::Sender<ControlCommand>,
    input: InputActor,
    responses: mpsc::Sender<WireMessage>,
    mut current_rx: watch::Receiver<Arc<SessionSnapshot>>,
    clipboard: Arc<ClipboardWorker>,
    vdd_tx: mpsc::Sender<VddRequest>,
    refresh: super::video::CaptureRefresh,
) -> Result<(), String> {
    let mut current = current_rx.borrow().clone();
    let mut bounds = VirtualDesktopBounds::from_monitors(&current.monitors).ok();
    let desktop_state = shared.has_ext(EXT_DESKTOP_STATE);
    let vdd = shared.has_ext(EXT_VIRTUAL_DISPLAY);
    let multi = shared.has_ext(EXT_MULTI_MONITOR_STREAM);
    let can_move = multi && desktop_state && shared.has_ext(tailnet_desk_protocol::EXT_MOVE_WINDOW);
    let (mut window_moves, worker) = crate::window_move::WindowMoves::queue();
    tokio::pin!(worker);
    let allow_clip_img = shared.has_ext(EXT_CLIPBOARD_IMAGE);
    let allow_clip_sync = shared.has_ext(EXT_CLIPBOARD_SYNC);
    let mut images = allow_clip_img.then(ClipboardImageAssembler::new);
    let mut actions = QuickActions {
        negotiated: shared.has_ext(EXT_QUICK_ACTION_CHORD),
        recent: VecDeque::new(),
    };
    let mut last = Instant::now();
    let mut released = false;
    let mut privacy = shared.privacy.subscribe();

    loop {
        // Never cancel a partially read TLS frame on a local pause.
        let packet = {
            let read = read_control_frame(reader, &input, last, &mut released);
            tokio::pin!(read);
            loop {
                tokio::select! {
                    biased;
                    _ = privacy.changed() => {
                        window_moves.revoke();
                        if let Some(asm) = images.as_mut() {
                            asm.clear();
                        }
                    }
                    result = &mut worker => return result,
                    packet = &mut read => break packet?,
                }
            }
        };
        let bytes = match packet {
            SessionPacket::Frame(bytes) => bytes,
            SessionPacket::Skip => continue,
            SessionPacket::OversizedInput => {
                responses
                    .send(WireMessage::Error {
                        code: ErrorCode::ProtocolMismatch,
                        message: "Input frame too large".into(),
                    })
                    .await
                    .map_err(|_| "Session ended".to_owned())?;
                continue;
            }
        };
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
                if view_only || held || current.desktop != DesktopKind::Default {
                    asm.clear();
                } else {
                    match asm.push_wire_frame(&bytes) {
                        Ok(Some(img)) => {
                            report_clipboard_admission(
                                clipboard.receive(
                                    shared.clipboard_epoch(),
                                    allow_clip_img,
                                    ClipboardPayload::Image(ClipboardImageData {
                                        width: img.width,
                                        height: img.height,
                                        png_bytes: img.png_bytes,
                                    }),
                                ),
                                &responses,
                            )
                            .await?;
                        }
                        Ok(None) => {}
                        Err(_) => asm.clear(),
                    }
                }
            }
            last = Instant::now();
            released = false;
            continue;
        }

        let Some(message) = decode_session_message(&bytes)? else {
            continue;
        };
        last = Instant::now();
        released = false;

        match message {
            WireMessage::Input(InputEvent::ReleaseAllKeys) => {
                let _ = input.release_all().await;
                continue;
            }
            cmd @ (WireMessage::ListDisplayModes { .. }
            | WireMessage::SetDisplayMode { .. }
            | WireMessage::ConfirmDisplayMode { .. }
            | WireMessage::RevertDisplayMode { .. })
                if shared.has_ext(super::EXT_DISPLAY_MODE) =>
            {
                let owner = shared.clone();
                let layout = current.clone();
                let wake = refresh.clone();
                let tx = responses.clone();
                let generation = owner.privacy.generation();
                let reply = tokio::task::spawn_blocking(move || {
                    let live = if live_desktop == DesktopKind::Default {
                        query_active_input_desktop().unwrap_or(DesktopKind::Unknown)
                    } else {
                        live_desktop
                    };
                    owner.display_command(cmd, &layout, live, generation, &wake, &tx)
                })
                .await
                .map_err(|_| "Display worker stopped")?;
                responses.send(reply).await.map_err(|_| "Session ended")?;
                continue;
            }
            cmd @ WireMessage::SetHostCurtain { .. } if shared.has_ext(super::EXT_HOST_CURTAIN) => {
                let reply = shared.display_command(
                    cmd,
                    &current,
                    live_desktop,
                    shared.privacy.generation(),
                    &refresh,
                    &responses,
                );
                responses.send(reply).await.map_err(|_| "Session ended")?;
                continue;
            }
            WireMessage::Ping { .. }
            | WireMessage::AckState { .. }
            | WireMessage::SessionControl(
                ControlCommand::Disconnect { .. } | ControlCommand::SetViewOnly { view_only: true },
            ) => {}
            _ if shared.privacy.paused() => continue,
            _ => {}
        }

        if let Some(reply) = held_monitor_response(&message, held, multi, &current.active_ids) {
            responses
                .send(reply)
                .await
                .map_err(|_| "Session ended".to_owned())?;
            continue;
        }
        match message {
            WireMessage::Input(InputEvent::KeyChord { steps }) => {
                let result = match actions.check(
                    current.desktop,
                    live_desktop,
                    bounds.filter(|_| !held && !view_only),
                    bytes.len(),
                    &steps,
                    last,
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
                    responses
                        .send(WireMessage::Error {
                            code,
                            message: message.into(),
                        })
                        .await
                        .map_err(|_| "Session ended".to_owned())?;
                }
            }
            _ if end_on_switch => break,
            WireMessage::WindowMove { request } if can_move => {
                let scope = crate::window_move::MoveScope {
                    epoch: current.epoch,
                    foreground: shared.has_ext(tailnet_desk_protocol::EXT_MOVE_FOREGROUND_WINDOW),
                    allowed: !held
                        && !view_only
                        && bounds.is_some()
                        && current.desktop == DesktopKind::Default,
                    monitors: current.monitors.clone(),
                    active_ids: current.active_ids.clone(),
                };
                let snapshot = current.clone();
                let live = current_rx.clone();
                let policy = shared.clone();
                let generation = shared.privacy.generation();
                window_moves.submit(request, scope, &responses, move || {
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
            }
            WireMessage::WindowMove { .. } => return Err("Window move was not negotiated".into()),
            WireMessage::RememberDevice { digest }
                if shared.has_ext(super::EXT_REMEMBER_DEVICE) =>
            {
                let offer = shared
                    .remember_offer
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                let expires_at_unix = offer
                    .filter(|o| {
                        !held
                            && current.desktop == DesktopKind::Default
                            && o.matches_view(view_only)
                    })
                    .and_then(|offer| offer.accept(&shared.devices, digest, now_unix()));
                responses
                    .send(WireMessage::RememberDeviceResult { expires_at_unix })
                    .await
                    .map_err(|_| "Session ended".to_owned())?;
            }
            WireMessage::Ping { timestamp_ms } => {
                responses
                    .send(WireMessage::Pong { timestamp_ms })
                    .await
                    .map_err(|_| "Session ended".to_owned())?;
            }
            WireMessage::AckState { epoch } if desktop_state => {
                if desktop_ok && epoch == current.epoch {
                    shared.ack_epoch(epoch, current.desktop, current.allow_uac);
                }
            }
            WireMessage::SessionControl(ControlCommand::Disconnect { .. }) => break,
            WireMessage::SessionControl(ControlCommand::SendSas) => {
                if view_only
                    || !desktop_state
                    || held
                    || !current.allow_uac
                    || !shared.allows_uac_control()
                {
                    let _ = responses.try_send(WireMessage::Error {
                        code: ErrorCode::Unauthorized,
                        message: "SAS unavailable for this session".into(),
                    });
                } else {
                    let policy = shared.clone();
                    let generation = policy.privacy.generation();
                    let sas_result = tokio::task::spawn_blocking(move || {
                        policy.privacy.permits(generation)
                            && !policy.is_held()
                            && send_sas(false).is_ok()
                    })
                    .await;
                    if !matches!(sas_result, Ok(true)) {
                        let _ = responses.try_send(WireMessage::Error {
                            code: ErrorCode::Unauthorized,
                            message: "SoftwareSASGeneration policy is not enabled".into(),
                        });
                    }
                }
            }
            WireMessage::SessionControl(ControlCommand::SetViewOnly {
                view_only: next_view,
            }) => {
                if !next_view && shared.devices.view_only() {
                    responses
                        .send(WireMessage::Error {
                            code: ErrorCode::Unauthorized,
                            message: "Fresh approval required for control".into(),
                        })
                        .await
                        .map_err(|_| "Session ended".to_owned())?;
                    continue;
                }
                if next_view && view_only {
                    continue;
                }
                if next_view {
                    window_moves.revoke();
                    if let Some(asm) = images.as_mut() {
                        asm.clear();
                    }
                    let _ = input.release_all().await;
                }
                shared.set_view_only(next_view);
                capture_control(
                    &ctl,
                    &refresh,
                    ControlCommand::SetViewOnly {
                        view_only: next_view,
                    },
                )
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
                    responses
                        .send(WireMessage::VirtualDisplayResult {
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
                        .await
                        .map_err(|_| "Session ended".to_owned())?;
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
                    responses
                        .send(WireMessage::VirtualDisplayResult {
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
                        .await
                        .map_err(|_| "Session ended".to_owned())?;
                }
            }
            WireMessage::RevealReceivedFile { transfer_id }
                if shared.has_ext(tailnet_desk_protocol::EXT_REMOTE_FILE_REVEAL) =>
            {
                if held || view_only || current.desktop != DesktopKind::Default {
                    let _ = responses.try_send(WireMessage::RevealReceivedFileResult {
                        transfer_id,
                        ok: false,
                        reason: Some(tailnet_desk_protocol::transfer_reason::DESKTOP.into()),
                    });
                } else {
                    super::files::handle_reveal_received_file(
                        transfer_id,
                        shared.clone(),
                        current_rx.clone(),
                        responses.clone(),
                    );
                }
            }
            WireMessage::HostFilePick { transfer_id, token }
                if shared.has_ext(tailnet_desk_protocol::EXT_HOST_FILE_PICKER) =>
            {
                super::files::handle_host_pick(
                    transfer_id,
                    Zeroizing::new(token),
                    shared.clone(),
                    current_rx.clone(),
                    responses.clone(),
                );
            }
            WireMessage::FileOffer {
                transfer_id,
                file_name,
                size_bytes,
                sha256_hex,
                token,
            } if shared.has_ext(EXT_FILE_TRANSFER) => {
                let token = Zeroizing::new(token);
                if held || view_only || current.desktop != DesktopKind::Default {
                    let _ = responses.try_send(WireMessage::FileAccept {
                        transfer_id,
                        accepted: false,
                        reason: Some(tailnet_desk_protocol::transfer_reason::DESKTOP.into()),
                        saved_name: None,
                        diag: None,
                    });
                } else {
                    handle_file_offer(
                        IncomingOffer {
                            transfer_id,
                            file_name,
                            size_bytes,
                            sha256_hex,
                            token,
                        },
                        shared.clone(),
                        current_rx.clone(),
                        responses.clone(),
                        shared.file_registry(),
                    );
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
                responses
                    .send(refusal)
                    .await
                    .map_err(|_| "Session ended".to_owned())?;
            }
            WireMessage::FileCancel { transfer_id, .. } if shared.has_ext(EXT_FILE_TRANSFER) => {
                shared.cancel_file_transfer(&transfer_id);
            }
            WireMessage::SessionControl(ControlCommand::RequestKeyframe) if desktop_ok => {
                capture_control(&ctl, &refresh, ControlCommand::RequestKeyframe).await?;
            }
            _ if held => continue,
            WireMessage::Input(_) if view_only || bounds.is_none() => continue,
            WireMessage::Input(event) => {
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
                let _ = input.inject(event, &current, vbounds).await;
            }
            WireMessage::SessionControl(cmd @ ControlCommand::SetActiveMonitors { .. })
                if multi =>
            {
                let _ = input.release_all().await;
                capture_control(&ctl, &refresh, cmd).await?;
            }
            WireMessage::SessionControl(cmd @ ControlCommand::SelectMonitor { monitor_id }) => {
                if !multi && !current.monitors.iter().any(|m| m.id == monitor_id) {
                    return Err("Unknown monitor".into());
                }
                let _ = input.release_all().await;
                capture_control(&ctl, &refresh, cmd).await?;
            }
            WireMessage::SessionControl(cmd @ ControlCommand::SetQuality { .. }) => {
                capture_control(&ctl, &refresh, cmd).await?;
            }
            WireMessage::ClipboardText { text, .. } => {
                if !view_only
                    && current.desktop == DesktopKind::Default
                    && text.len() <= 1024 * 1024
                    && bytes.len() <= MAX_CLIPBOARD_TEXT_WIRE_BYTES
                {
                    report_clipboard_admission(
                        clipboard.receive(
                            shared.clipboard_epoch(),
                            allow_clip_img,
                            ClipboardPayload::Text(text),
                        ),
                        &responses,
                    )
                    .await?;
                }
            }
            WireMessage::SessionControl(ControlCommand::RequestClipboard) => {
                if allow_clip_sync && current.desktop == DesktopKind::Default {
                    report_clipboard_admission(
                        clipboard.serve_pull(
                            shared.clipboard_epoch(),
                            shared.display_epoch(),
                            allow_clip_img,
                        ),
                        &responses,
                    )
                    .await?;
                }
            }
            _ => return Err("Unsupported or unauthorized command".into()),
        }
    }
    Ok(())
}

fn verification_error(error: &TailnetError) -> &'static str {
    match error {
        TailnetError::TailscaleUnavailable(_) | TailnetError::Parse(_) => {
            "Peer verification unavailable"
        }
        _ => "Peer identity changed",
    }
}

async fn reverify_peer(peer: VerifiedPeer) -> Result<(), String> {
    loop {
        tokio::time::sleep(Duration::from_secs(45)).await;
        let ip = peer.tailscale_ip;
        for delay in [0u64, 1, 2, 5] {
            if delay != 0 {
                tokio::time::sleep(Duration::from_secs(delay)).await;
            }
            match tokio::task::spawn_blocking(move || CliTailscaleClient::new().verify_peer(ip))
                .await
            {
                Ok(Ok(checked)) => {
                    if checked.peer_id != peer.peer_id
                        || checked.tailnet_name != peer.tailnet_name
                        || checked.tailscale_ip != ip
                        || checked.is_expired(now_unix())
                    {
                        return Err("Peer identity changed".into());
                    }
                    break;
                }
                Ok(Err(e)) if !is_transient_error(verification_error(&e)) => {
                    return Err("Peer identity changed".into())
                }
                _ if delay == 5 => return Err("Peer verification unavailable".into()),
                _ => continue,
            }
        }
    }
}

pub(super) struct ActiveSessionArgs {
    pub(super) stream: TailnetTlsStream,
    pub(super) source: MultiMonitorCaptureManager,
    pub(super) monitors: Vec<MonitorInfo>,
    pub(super) capabilities: Vec<Capability>,
    pub(super) resumed: bool,
    pub(super) shared: Arc<SessionShared>,
    pub(super) cancel_rx: oneshot::Receiver<()>,
}

// Also runs when the listener aborts the session future on a scope change.
struct SessionGuard<'a>(&'a SessionShared);

impl Drop for SessionGuard<'_> {
    fn drop(&mut self) {
        self.0.ended.store(true, Ordering::Release);
        let mut inner = self.0.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.desktop_held = true;
        self.0.privacy.invalidate_clipboard();
        drop(inner);
        self.0
            .temporary_vdd
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .display
            .detach();
        self.0.cancel_all_file_transfers();
    }
}

pub(super) async fn run_active_session(args: ActiveSessionArgs) -> Result<(), String> {
    let ActiveSessionArgs {
        stream,
        source,
        monitors,
        capabilities,
        resumed,
        shared,
        mut cancel_rx,
    } = args;

    let file_guard = SessionGuard(&shared);
    let _hotkey = super::hotkey::Hotkey::start(&shared.worker_state, &shared.temporary_vdd);
    let allow_uac = shared.allows_uac_control();
    wake_display(allow_uac).await?;
    let mut initial = SessionSnapshot::initial(monitors.clone(), allow_uac);
    if shared.has_ext(EXT_DESKTOP_STATE) {
        initial.desktop = crate::console_desktop();
    }
    let initial_snapshot = Arc::new(initial);
    let (snapshot_tx, snapshot_rx) = watch::channel(initial_snapshot);
    let (layouts_tx, layouts_rx) = watch::channel(monitors.clone());
    let (inventory_tx, inventory_rx) = watch::channel(None);
    let (responses_tx, responses_rx) = mpsc::channel(32);
    let (ctl_tx, ctl_rx) = mpsc::channel(64);
    let (vdd_tx, vdd_rx) = mpsc::channel(2);
    // Each queue entry now covers a whole clipboard payload, including all image chunks.
    let (clip_out_tx, clip_out_rx) = mpsc::channel::<OutboundClipBatch>(1);
    let (cap_tx, writer_rx) = video_channel();

    let tagged = shared.has_ext(EXT_MULTI_MONITOR_STREAM);
    let dynamic = shared.has_ext(EXT_VIRTUAL_DISPLAY);
    let clip_sync = shared.has_ext(EXT_CLIPBOARD_SYNC);
    let clip_img = shared.has_ext(EXT_CLIPBOARD_IMAGE);
    let h264 = capabilities.contains(&Capability::H264AnnexB);

    let input = InputActor::spawn(allow_uac, shared.scope_held.clone(), shared.privacy.clone())?;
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
            tagged,
            dynamic,
        },
        ctl_rx,
        cap_tx,
        bridge,
    )?;

    let mut privacy_updates = shared.privacy.subscribe();
    let mut restored_rx = snapshot_tx.subscribe();
    let wait_for_restore = resumed && !monitors.is_empty();
    let initial_headless = monitors.is_empty();
    let (mut reader, mut writer) = tokio::io::split(stream);

    let result = tokio::select! {
        biased;
        _ = &mut cancel_rx => Ok(()),
        // Release keys independently of a blocked control reader or display driver.
        _ = async {
            while privacy_updates.changed().await.is_ok() {
                refresh.wake();
                let _ = input.release_all().await;
            }
        } => Err("Session ended".into()),
        r = reverify_peer(shared.peer.clone()) => r,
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
            run_vdd_manager(shared.clone(), initial_headless, refresh.clone(), vdd_rx, inventory_tx, responses_tx.clone()).await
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
            clip_out_rx,
        ) => r,
        _ = watch_clipboard(clipboard.clone(), clip_img), if clip_sync => Ok(()),
    };

    drop(file_guard);
    let _ = input.release_all().await;
    result
}

pub(super) fn cleanup_temporary_vdd(ids: Vec<u32>) {
    if ids.is_empty() {
        return;
    }
    let _ = thread::Builder::new()
        .name("svc-vdd-cleanup".into())
        .spawn(move || {
            let mut pending = ids;
            pending.reverse();
            for attempt in 0..=10 {
                if attempt > 0 {
                    thread::sleep(Duration::from_secs(1));
                }
                if query_active_input_desktop().ok() != Some(DesktopKind::Default) {
                    continue;
                }
                pending.retain(|id| {
                    let inventory = probe_display_inventory();
                    inventory.driver_state == "enumerationError"
                        || (inventory.managed_monitor_ids.contains(id)
                            && vdd_control::remove_virtual_monitor(*id).is_err())
                });
                if pending.is_empty() {
                    return;
                }
            }
        });
}

#[cfg(test)]
pub(super) fn clipboard_fixture() -> (SessionShared, std::path::PathBuf) {
    let dir =
        std::env::temp_dir().join(format!("tnd-svc-sess-clip-{:016x}", rand::random::<u64>()));
    let worker_state = Arc::new(WorkerState::new(store::HostStore::for_dir(
        dir.clone(),
        false,
    )));
    let peer = VerifiedPeer {
        peer_id: "viewer-1".into(),
        tailnet_name: "office.ts.net".into(),
        tailscale_ip: std::net::Ipv4Addr::new(100, 64, 0, 5),
        host_name: "viewer".into(),
        dns_name: "viewer.office.ts.net".into(),
        verified_at_unix: now_unix(),
        ttl_secs: 300,
    };
    let shared = SessionShared::new(
        "sess-1".into(),
        peer,
        vec![EXT_CLIPBOARD_SYNC.into(), EXT_CLIPBOARD_IMAGE.into()],
        false,
        worker_state,
        Arc::default(),
    );
    (shared, dir)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let mut auto = HeadlessAuto::new(true);
        assert!(auto.observe("ready", 0));
        auto.complete(&Err("timeout".into()));
        assert!(!auto.observe("ready", 1));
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

    #[tokio::test]
    async fn pause_rejects_input_clipboard_files_sas_and_display_but_keeps_controls_alive() {
        let (mut session, dir) = clipboard_fixture();
        session.extensions.extend(
            [
                EXT_DESKTOP_STATE,
                EXT_MULTI_MONITOR_STREAM,
                EXT_VIRTUAL_DISPLAY,
                EXT_FILE_TRANSFER,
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
            WireMessage::FileOffer {
                transfer_id: "file1".into(),
                file_name: "test".into(),
                size_bytes: 1,
                sha256_hex: "a".repeat(64),
                token: "b".repeat(64),
            },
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
            Ok(ControlCommand::SetViewOnly { view_only: true })
        ));
        assert!(commands.is_empty() && requests.try_recv().is_err());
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

    #[test]
    fn mode_changes_survive_default_layout_barriers_but_not_desktop_loss() {
        use WireMessage::*;
        let (shared, dir) = clipboard_fixture();
        let layout = SessionSnapshot::initial(sample_monitors(), false);
        let monitor_id = layout.monitors[0].id;
        let wake = super::super::video::CaptureRefresh::for_test();
        let (tx, _rx) = mpsc::channel(2);
        {
            let mut session = shared.temporary_vdd.lock().unwrap();
            session.display.mock_modes();
            session.display.set_allowed(true);
        }
        let run = |cmd| shared.display_command(cmd, &layout, DesktopKind::Default, 0, &wake, &tx);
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
        shared.set_view_only(true);
        assert!(matches!(run(list.clone()), DisplayModes { ok: true, .. }));
        shared.set_view_only(false);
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
        transition(2, DesktopKind::Default);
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
        for desktop in [
            DesktopKind::Winlogon,
            DesktopKind::ScreenSaver,
            DesktopKind::Unknown,
        ] {
            transition(3, desktop);
            assert_blocked();
        }
        transition(4, DesktopKind::Default);
        shared.scope_held.store(true, Ordering::Release);
        assert_blocked();
        shared.scope_held.store(false, Ordering::Release);
        shared.temporary_vdd.lock().unwrap().closed = true;
        assert_blocked();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn display_mode_denials_precede_driver_calls_for_set_and_revert() {
        let (shared, dir) = clipboard_fixture();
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

    #[tokio::test]
    async fn input_policy_bypasses_backpressure_and_replies_do_not_block() {
        let (tx, mut rx) = mpsc::channel(1);
        let input = InputActor {
            tx,
            allow_uac: Arc::new(AtomicBool::new(true)),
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
        tx.try_send(ControlCommand::RequestKeyframe).unwrap();
        let (result, ()) = tokio::join!(
            capture_control(
                &tx,
                &refresh,
                ControlCommand::SelectMonitor { monitor_id: 4 }
            ),
            async {
                assert!(matches!(
                    rx.recv().await,
                    Some(ControlCommand::RequestKeyframe)
                ));
                assert!(matches!(
                    rx.recv().await,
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
            vdd_unavailable_reason("notInstalled", true, true, 0),
            Some("notInstalled")
        );
        assert_eq!(
            vdd_unavailable_reason("restartRequired", true, true, 0),
            Some("restartRequired")
        );
        assert_eq!(
            vdd_unavailable_reason("enumerationError", true, true, 0),
            Some("enumerationError")
        );
        assert_eq!(
            vdd_unavailable_reason("ready", false, true, 0),
            Some("policyDisabled")
        );
        assert_eq!(
            vdd_unavailable_reason("ready", true, false, 0),
            Some("noFreeSlot")
        );
        assert_eq!(
            vdd_unavailable_reason("ready", true, true, 4),
            Some("noFreeSlot")
        );
        assert_eq!(vdd_unavailable_reason("ready", true, true, 2), None);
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
    async fn clipboard_admission_distinguishes_pressure_from_worker_shutdown() {
        let (responses, mut rx) = mpsc::channel(1);
        report_clipboard_admission(Ok(()), &responses)
            .await
            .unwrap();
        assert!(rx.is_empty());
        report_clipboard_admission(Err(QueueError::Full), &responses)
            .await
            .unwrap();
        assert!(matches!(
            rx.try_recv(),
            Ok(WireMessage::Error {
                code: ErrorCode::RateLimited,
                ..
            })
        ));
        assert!(
            report_clipboard_admission(Err(QueueError::Closed), &responses)
                .await
                .is_err()
        );
        assert!(rx.is_empty());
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
        // Default ON for non-view-only sessions.
        assert!(shared.allows_uac_control());

        // Mid-session toggle OFF immediately disables UAC control.
        let mut opts = shared.options();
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
}

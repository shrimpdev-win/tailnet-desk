mod display;
mod reconnect;
#[cfg(test)]
mod rtt_tests;
use crate::{
    clipboard,
    commands::{frame_ready, session_changed},
    state::*,
    storage,
};
pub(crate) use display::{repeat_cursors, reset_cursor_windows, show_cursors_again};
pub(crate) use reconnect::RECONNECT_MAX;
use std::{
    collections::VecDeque,
    future::Future,
    net::SocketAddr,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tailnet_desk_input::ClipboardPayload;
use tailnet_desk_protocol::recovery::*;
use tailnet_desk_protocol::*;
use tailnet_desk_tailnet::{
    CliTailscaleClient, TailnetError, TailnetTlsClient, TailnetTlsStream, TailscaleClient,
    VerifiedPeer, BACKGROUND_CLI_TIMEOUT,
};
use tauri::{AppHandle, Emitter, Manager};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{mpsc, oneshot},
    time::{interval, timeout},
};
use zeroize::{Zeroize, Zeroizing};

const VIEWER_QUEUE_CAPACITY: usize = 256;
/// A connection on which nothing arrives for this long is dead.
const VIEWER_IDLE: Duration = Duration::from_secs(30);
// Every negotiated multi-monitor video packet, fragmented or not, fits 16 KiB on the wire.
const MAX_TAGGED_VIDEO_BYTES: usize = 16 * 1024 - FRAME_HEADER_LEN;
// Re-chunk outbound TCI1 clipboard images to 32 KiB so input/mouse preempts promptly.
// v1.1.0 ClipboardImageAssembler accepts any chunk length <= CLIPBOARD_IMAGE_CHUNK_BYTES (128 KiB).
const VIEWER_CLIPBOARD_IMAGE_CHUNK_BYTES: usize = 32 * 1024;
const CLIPBOARD_IMAGE_ENVELOPE_LEN: usize = 60;
const CLIPBOARD_IMAGE_OFFSET_POS: usize = FRAME_HEADER_LEN + 4 + 8 + 4 + 4 + 4;
/// Consecutive pointer-motion frames after which one waiting clipboard chunk
/// (<= 32 KiB) is let through, so uploads finish under endless mouse movement.
const MOTION_BURST_BEFORE_CLIPBOARD: usize = 8;

// Only locally classified transport failures can enter the resume path.
pub(crate) fn transient(error: &str) -> bool {
    is_transient_error(error)
        || matches!(error, HOST_RESTARTING | crate::viewer::SUBSCRIPTION_TIMEOUT)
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
    multi: Option<bool>,
) -> R<([u8; FRAME_HEADER_LEN], FrameHeader)> {
    let mut raw = [0; FRAME_HEADER_LEN];
    reader
        .read_exact(&mut raw)
        .await
        .map_err(|_| CONNECTION_CLOSED)?;
    // Viewer sockets must enforce the negotiated envelope even when paused
    // and dropping video before the assembler sees it.
    let tagged = multi.unwrap_or(raw[7] & FRAME_FLAG_MONITOR_TAGGED != 0);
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

    /// Reuses an already-validated unfragmented `FrameKind::Video` buffer by
    /// stripping the 12-byte TNDK header in place without allocating a second copy.
    fn take_unfragmented_video_payload(self) -> Option<Vec<u8>> {
        match self {
            Self::Plain(mut raw)
                if raw.len() >= FRAME_HEADER_LEN
                    && raw[6] == FrameKind::Video as u8
                    && raw[7] == 0 =>
            {
                let len = u32::from_be_bytes([raw[8], raw[9], raw[10], raw[11]]) as usize;
                if raw.len() == FRAME_HEADER_LEN + len {
                    raw.drain(..FRAME_HEADER_LEN);
                    return Some(raw);
                }
                None
            }
            _ => None,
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
fn frame_buffer(
    raw: [u8; FRAME_HEADER_LEN],
    size: usize,
    allocation_failed: impl FnOnce(),
) -> R<Vec<u8>> {
    let total = FRAME_HEADER_LEN.checked_add(size).ok_or("Invalid frame")?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(total).map_err(|_| {
        allocation_failed();
        "Frame allocation failed"
    })?;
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
    let mut packet = Packet::new(frame_buffer(
        raw,
        size,
        tailnet_desk_capture::memory::allocation_failed,
    )?);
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

pub(crate) async fn packet(reader: &mut (impl AsyncRead + Unpin), limit: usize) -> R<Packet> {
    let (raw, header) = read_header(reader, None).await?;
    read_body(reader, raw, header.payload_len as usize, limit).await
}

// Only authenticated desktop sockets may skip a clipboard frame. The header
// decoder already bounded its declared length by MAX_FRAME_PAYLOAD_BYTES.
pub(crate) async fn session_packet(
    reader: &mut (impl AsyncRead + Unpin),
    limit: usize,
) -> R<Option<Zeroizing<Vec<u8>>>> {
    // The local host reader retains its original guarded buffer contract.
    Ok(viewer_packet(reader, limit, None)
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
    multi: Option<bool>,
) -> R<Option<Packet>> {
    let (raw, header) = read_header(reader, multi).await?;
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
                .map_err(|_| TRUNCATED_FRAME)?;
            remaining -= n;
        }
        return Ok(None);
    }
    let limit = if header.kind == FrameKind::Video && multi == Some(true) {
        limit.min(MAX_TAGGED_VIDEO_BYTES)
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

pub(crate) async fn auth_read(stream: &mut (impl AsyncRead + Unpin)) -> R<WireMessage> {
    let bytes = packet(stream, MAX_PRE_AUTH_PAYLOAD_BYTES).await?;
    decode_pre_auth_wire_message(&bytes)
        .map(|(m, _)| m)
        .map_err(|_| "Invalid authentication message".into())
}

fn zeroize_wire_secrets(msg: &mut WireMessage) {
    match msg {
        WireMessage::AuthRequest {
            pin_or_token,
            otp_code,
            ..
        } => {
            if let Some(pin) = pin_or_token {
                pin.zeroize();
            }
            if let Some(otp) = otp_code {
                otp.zeroize();
            }
        }
        WireMessage::AuthResponse {
            resume_token: Some(pin),
            ..
        }
        | WireMessage::HostFilePick { token: pin, .. }
        | WireMessage::FileOffer { token: pin, .. }
        | WireMessage::FileStreamAttach { token: pin, .. } => {
            pin.zeroize();
        }
        _ => {}
    }
}

pub(crate) async fn write(writer: &mut (impl AsyncWrite + Unpin), mut msg: WireMessage) -> R<()> {
    let bytes = encode_wire_message(&msg);
    zeroize_wire_secrets(&mut msg);
    let bytes = Packet::new(bytes.map_err(|_| "Cannot encode message")?);
    write_frame(writer, &bytes).await
}

pub(crate) async fn write_frame(writer: &mut (impl AsyncWrite + Unpin), bytes: &[u8]) -> R<()> {
    timeout(Duration::from_secs(5), async {
        writer.write_all(bytes).await?;
        writer.flush().await
    })
    .await
    .map_err(|_| SEND_TIMEOUT)?
    .map_err(|_| SEND_FAILED.into())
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

/// The viewer's side of a connection. Ending a session cancels the write that is
/// running, and a frame may be on its way only in part. Whatever follows would be read
/// as its missing bytes, so they have to go first.
struct ViewerWriter<W> {
    inner: W,
    // What is missing from the frame that was begun last.
    rest: Zeroizing<Vec<u8>>,
}

impl<W: AsyncWrite + Unpin> ViewerWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            rest: Zeroizing::default(),
        }
    }

    /// Says goodbye, unless the network is too slow even for the begun frame.
    async fn close(mut self) {
        let rest = std::mem::take(&mut self.rest);
        let whole = timeout(Duration::from_millis(500), self.inner.write_all(&rest)).await;
        if matches!(whole, Ok(Ok(()))) {
            shutdown(&mut self.inner).await;
        }
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for ViewerWriter<W> {
    // Every write starts with a whole frame and goes on with what was not accepted.
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bytes: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let result = std::pin::Pin::new(&mut self.inner).poll_write(cx, bytes);
        if let std::task::Poll::Ready(Ok(n)) = result {
            if !self.rest.is_empty() {
                self.rest.as_mut_slice().zeroize();
                self.rest.clear();
            }
            if n < bytes.len() {
                self.rest.extend_from_slice(&bytes[n..]);
            }
        }
        result
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn closing_finishes_the_begun_frame_or_adds_nothing_to_it() {
    let text = WireMessage::ClipboardText {
        text: "a".repeat(600),
        sequence: 1,
    };
    let whole = encode_wire_message(&text).unwrap();
    for stuck in [false, true] {
        let (tx, mut rx) = tokio::io::duplex(64);
        let mut writer = ViewerWriter::new(tx);
        // The session ends while the socket takes no more.
        let write = write_frame(&mut writer, &whole);
        assert!(timeout(Duration::from_millis(10), write).await.is_err());
        if stuck {
            writer.close().await;
            let mut sent = Vec::new();
            rx.read_to_end(&mut sent).await.unwrap();
            assert_eq!(sent, whole[..64]);
            continue;
        }
        let closing = tokio::spawn(writer.close());
        for expected in [
            text.clone(),
            WireMessage::Input(InputEvent::ReleaseAllKeys),
            WireMessage::SessionControl(ControlCommand::Disconnect {
                reason: "Closed".into(),
            }),
        ] {
            let frame = packet(&mut rx, 4096).await.unwrap();
            assert_eq!(decode_wire_message(&frame).unwrap().0, expected);
        }
        closing.await.unwrap();
    }
}

fn verification_error(peer: &VerifiedPeer, error: TailnetError) -> String {
    match error {
        e if e.is_offline_peer(peer) => CONNECTION_CLOSED,
        TailnetError::TailscaleUnavailable(_)
        | TailnetError::TailscaleTimeout
        | TailnetError::Parse(_) => PEER_UNAVAILABLE,
        _ => "Peer identity changed",
    }
    .into()
}

fn same_binding(prior: &VerifiedPeer, current: &VerifiedPeer) -> bool {
    current.peer_id == prior.peer_id
        && current.tailnet_name == prior.tailnet_name
        && current
            .tag_dns_suffix()
            .eq_ignore_ascii_case(prior.tag_dns_suffix())
        && current.tailscale_ip == prior.tailscale_ip
}

pub(crate) fn verify_binding(prior: &VerifiedPeer, current: &VerifiedPeer) -> R<()> {
    if !same_binding(prior, current) || current.is_expired(now_unix()?) {
        return Err("Peer identity changed".into());
    }
    Ok(())
}

async fn refresh_peer_with_local_id(peer: &VerifiedPeer) -> R<(VerifiedPeer, Option<String>)> {
    let ip = peer.tailscale_ip;
    let current = blocking(move || Ok(CliTailscaleClient::new().verify_peer_with_local_id(ip)))
        .await?
        .map_err(|e| verification_error(peer, e))?;
    verify_binding(peer, &current.0)?;
    Ok(current)
}

/// A handshake must never fall back to the evidence from before a prompt.
pub(crate) async fn refresh_verified_peer(peer: &VerifiedPeer) -> R<VerifiedPeer> {
    refresh_peer_with_local_id(peer).await.map(|(peer, _)| peer)
}

async fn peer_tag_policy(app: &AppHandle) -> R<PeerTagPolicy> {
    let app = app.clone();
    blocking(move || crate::device_access::peer_tag_policy(&app)).await
}

// A newer session proof cannot turn an explicitly denied enrollment or
// reconnect lookup into a grant. Both must satisfy the same policy snapshot.
fn check_superseded_lookup(
    policy: &PeerTagPolicy,
    requested: &VerifiedPeer,
    latest: &VerifiedPeer,
    now: u64,
) -> R<()> {
    crate::device_access::check_peer_tags(policy, requested, now)?;
    crate::device_access::check_peer_tags(policy, latest, now)
}

// Publish the new evidence before reading the policy. A simultaneous edit
// either sees this proof or is already reflected in the policy we read.
async fn require_bound_peer(
    app: &AppHandle,
    mut peer: VerifiedPeer,
    bind: impl FnOnce(&mut VerifiedPeer) -> R<Option<VerifiedPeer>>,
) -> R<VerifiedPeer> {
    let superseded = bind(&mut peer)?;
    let app = app.clone();
    blocking(move || {
        if let Some(requested) = superseded {
            let policy = crate::device_access::peer_tag_policy(&app)?;
            let now = now_unix().map_err(|_| crate::device_access::TAG_POLICY_UNAVAILABLE)?;
            check_superseded_lookup(&policy, &requested, &peer, now)?;
        } else {
            crate::device_access::require_peer_tags(&app, &peer)?;
        }
        Ok(peer)
    })
    .await
}

// A resumed connection can share its predecessor's session ID and peer.
// Never publish a late success or failure to a replacement transport.
struct PeerLink<'a> {
    state: &'a AppState,
    id: &'a str,
    sender: Option<mpsc::WeakSender<WireMessage>>,
    attempt: u8,
    motion: Arc<PointerMotion>,
}

impl<'a> PeerLink<'a> {
    fn capture(state: &'a AppState, id: &'a str) -> R<Self> {
        let mut inner = state.lock()?;
        let s = inner.session(id)?;
        Ok(Self {
            state,
            id,
            sender: s.sender.as_ref().map(mpsc::Sender::downgrade),
            attempt: s.info.reconnect_attempt,
            motion: Arc::clone(&s.motion),
        })
    }

    fn session_evidence<'s>(&self, inner: &'s mut Inner) -> R<&'s mut Session> {
        let s = inner.session(self.id)?;
        let same_link = match (&self.sender, &s.sender) {
            (Some(old), Some(tx)) => old.upgrade().is_some_and(|old| old.same_channel(tx)),
            // A recovery attempt has no writer until its display is restored.
            (None, None) => self.attempt == s.info.reconnect_attempt,
            _ => false,
        };
        if !same_link || !Arc::ptr_eq(&self.motion, &s.motion) || s.info.state == "disconnected" {
            return Err("Session ended".into());
        }
        Ok(s)
    }

    fn invalidate(&self, expected: &VerifiedPeer) -> R<()> {
        let mut inner = self.state.lock()?;
        let session = self.session_evidence(&mut inner)?;
        let active = session.peer.as_mut().ok_or("Missing peer")?;
        if !same_binding(active, expected) {
            return Err("Peer identity changed".into());
        }
        session.tag_history.invalidate(active, now_unix()?);
        Ok(())
    }
}

fn bind_session_peer(link: &PeerLink<'_>, current: &mut VerifiedPeer) -> R<Option<VerifiedPeer>> {
    let mut inner = link.state.lock()?;
    let session = link.session_evidence(&mut inner)?;
    let prior = session.peer.as_mut().ok_or("Missing peer")?;
    verify_binding(prior, current)?;
    session.tag_history.constrain(prior, current);
    // Enrollment, file access and periodic verification can finish out of order.
    // Keep the newest proof in the session and return any superseded lookup
    // to the operation that specifically requested it.
    if prior.verified_at_unix > current.verified_at_unix {
        verify_binding(current, prior)?;
        return Ok(Some(std::mem::replace(current, prior.clone())));
    }
    prior.clone_from(current);
    Ok(None)
}

#[derive(Clone, Copy)]
enum ViewerProof<'a> {
    Opening(&'a Reservation),
    Existing(&'a PeerLink<'a>),
}

impl ViewerProof<'_> {
    fn bind(self, peer: &mut VerifiedPeer) -> R<Option<VerifiedPeer>> {
        match self {
            Self::Opening(slot) => slot.bind_verified_peer(peer).map(|()| None),
            Self::Existing(link) => bind_session_peer(link, peer),
        }
    }

    // Only a failed peer lookup withdraws membership. An initial reservation
    // is dropped on failure, but a reconnect or consent check can be retried.
    fn lookup<T>(self, peer: &VerifiedPeer, result: R<T>) -> R<T> {
        if let (Self::Existing(link), Err(_)) = (self, &result) {
            link.invalidate(peer)?;
        }
        result
    }
}

// Skipping a lookup saves the identity check, not the right to reuse TLS-time
// tags after a policy edit. Publish the withdrawal before checking policy again.
// This is not a failed lookup and must not advance the failure watermark.
fn bind_cached_identity(
    peer: &mut VerifiedPeer,
    proof: ViewerProof<'_>,
) -> R<Option<VerifiedPeer>> {
    peer.invalidate_tags();
    proof.bind(peer)
}

#[derive(Clone, Copy)]
enum ViewerRefresh {
    Interim,
    Activation { tagged_at_tls: bool },
}

impl ViewerRefresh {
    // An intermediate wait can withdraw cached tags. Remember only whether a
    // fresh lookup is useful at activation, never the original memberships.
    fn from_tls(peer: &VerifiedPeer) -> Self {
        Self::Activation {
            tagged_at_tls: !peer.tags.is_empty(),
        }
    }

    fn needs_lookup(self, peer: &VerifiedPeer, policy: &PeerTagPolicy, now: u64) -> bool {
        policy.is_restricted()
            || peer.is_expired(now)
            || matches!(self, Self::Activation { tagged_at_tls }
                if tagged_at_tls || !peer.tags.is_empty())
    }
}

/// An unavailable optional lookup can preserve an unexpired identity, but
/// never its tags. A different peer or an expired identity cannot use it.
pub(crate) fn optional_tag_proof(
    prior: &VerifiedPeer,
    lookup: R<VerifiedPeer>,
) -> R<Option<VerifiedPeer>> {
    match lookup {
        Ok(peer) => Ok(Some(peer)),
        Err(e) if e == PEER_UNAVAILABLE && !prior.is_expired(now_unix()?) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Publish current membership after approval so a later policy edit can
/// keep matching connections without authorizing from pre-approval tags.
async fn refresh_viewer_peer(
    app: &AppHandle,
    peer: VerifiedPeer,
    proof: ViewerProof<'_>,
    refresh: ViewerRefresh,
) -> R<VerifiedPeer> {
    let policy = peer_tag_policy(app).await?;
    let peer = if refresh.needs_lookup(&peer, &policy, now_unix()?) {
        let lookup = proof.lookup(&peer, refresh_verified_peer(&peer).await);
        let result = if policy.is_restricted() {
            Some(lookup?)
        } else {
            optional_tag_proof(&peer, lookup)?
        };
        match result {
            Some(current) => require_bound_peer(app, current, |p| proof.bind(p)).await?,
            None => require_bound_peer(app, peer, |p| bind_cached_identity(p, proof)).await?,
        }
    } else if peer.tags_verified {
        // An untagged TLS sample is evidence too, not reusable after a wait.
        require_bound_peer(app, peer, |p| bind_cached_identity(p, proof)).await?
    } else {
        peer
    };
    check_outbound_unlocked(&app.state::<AppState>(), &peer.peer_id)?;
    Ok(peer)
}

// Only passed from `verify_live_peer` to `verify_with_retry`, which never returns it.
const VERIFICATION_SLOW: &str = "Peer verification timed out";

async fn verify_live_peer(peer: &VerifiedPeer) -> R<VerifiedPeer> {
    let ip = peer.tailscale_ip;
    blocking(move || {
        Ok(CliTailscaleClient::new()
            .with_timeout(BACKGROUND_CLI_TIMEOUT)
            .verify_peer(ip))
    })
    .await?
    .map_err(|e| match e {
        TailnetError::TailscaleTimeout => VERIFICATION_SLOW.into(),
        e => verification_error(peer, e),
    })
}

fn verification_lifetime(peer: &VerifiedPeer, now: u64) -> Duration {
    let Some(age) = now.checked_sub(peer.verified_at_unix) else {
        return Duration::ZERO;
    };
    Duration::from_secs(peer.ttl_secs.saturating_sub(age))
}

fn verification_delay(peer: &VerifiedPeer, now: u64) -> Duration {
    verification_lifetime(peer, now).min(Duration::from_secs(45))
}

// Both roles check the authoritative tag policy. Only the node accepting
// control owns inbound rules and a remembered-device lease for this link.
async fn check_live_inbound(
    link: &PeerLink<'_>,
    local_store: impl FnOnce() -> R<tailnet_desk_service::HostStore>,
) -> R<()> {
    let (peer, mode, view_only, devices) = {
        let mut inner = link.state.lock()?;
        let session = link.session_evidence(&mut inner)?;
        if !session.info.is_host {
            return Ok(());
        }
        (
            session.peer.clone().ok_or("Missing verified peer")?,
            session.host_auth_mode,
            session.info.view_only,
            session.devices.clone(),
        )
    };
    let store = local_store()?;
    blocking(move || crate::host::check_live_host(&store, &peer, mode, view_only, &devices)).await
}

pub(crate) async fn reverify(app: &AppHandle, id: &str, mut peer: VerifiedPeer) -> R<()> {
    let state = app.state::<AppState>();
    let link = PeerLink::capture(&state, id)?;
    loop {
        tokio::time::sleep(verification_delay(&peer, now_unix()?)).await;
        let current = verify_with_retry(
            &peer,
            || verify_live_peer(&peer),
            || async {
                allow_verification_grace(&link, &peer, peer_tag_policy(app)).await?;
                check_live_inbound(&link, || crate::device_access::local_store(app)).await
            },
        )
        .await?;
        if let Some(current) = current {
            // Periodic verification authorizes no new operation. Only the
            // latest proof determines whether the live connection may stay.
            peer = require_bound_peer(app, current, |p| bind_session_peer(&link, p).map(|_| None))
                .await?;
            check_live_inbound(&link, || crate::device_access::local_store(app)).await?;
        } else {
            peer.invalidate_tags();
        }
    }
}

async fn allow_verification_grace(
    link: &PeerLink<'_>,
    expected: &VerifiedPeer,
    policy: impl Future<Output = R<PeerTagPolicy>>,
) -> R<()> {
    // Drop membership immediately, even if the failed lookup could normally
    // be retried. An edit while the IPC runs must see the missing evidence.
    link.invalidate(expected)?;
    let policy = policy
        .await
        .map_err(|_| crate::device_access::TAG_POLICY_UNAVAILABLE)?;
    if policy.is_restricted() {
        return Err(crate::device_access::TAG_NOT_ALLOWED.into());
    }
    Ok(())
}

/// None is a timeout, not new evidence. Only an unrestricted live session
/// may retain the old identity, and never beyond its original expiry.
async fn verify_with_retry<F: Future<Output = R<VerifiedPeer>>, G: Future<Output = R<()>>>(
    peer: &VerifiedPeer,
    mut verify: impl FnMut() -> F,
    mut allow_grace: impl FnMut() -> G,
) -> R<Option<VerifiedPeer>> {
    let started = tokio::time::Instant::now();
    let lifetime = verification_lifetime(peer, now_unix()?);
    // The first lookup can replace an expired identity. Only retries depend
    // on the old one, including the backoff and time spent inside the CLI.
    let mut answer = verify().await;
    let mut delays = [1, 2, 5].into_iter();
    loop {
        let error = match answer {
            Ok(current) => {
                verify_binding(peer, &current)?;
                return Ok(Some(current));
            }
            Err(error) => error,
        };
        allow_grace().await?;
        if !matches!(error.as_str(), VERIFICATION_SLOW | PEER_UNAVAILABLE) {
            return Err(error);
        }
        let remaining = lifetime
            .saturating_sub(started.elapsed())
            .min(verification_lifetime(peer, now_unix()?));
        if remaining.is_zero() {
            return Err(PEER_UNAVAILABLE.into());
        }
        let Some(delay) = delays.next() else {
            return if error == VERIFICATION_SLOW {
                Ok(None)
            } else {
                Err(error)
            };
        };
        answer = tokio::select! {
            biased;
            _ = tokio::time::sleep(remaining) => return Err(PEER_UNAVAILABLE.into()),
            result = async {
                tokio::time::sleep(Duration::from_secs(delay)).await;
                verify().await
            } => result,
        };
    }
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
        pause: None,
        host_curtain_active: false,
        can_host_curtain: false,
        host_curtain_reason: None,
        display_state: if waiting { "waitingDisplay" } else { "ready" }.into(),
        uipi_blocked: false,
        can_add_virtual_display: false,
        can_remove_virtual_display: false,
        managed_virtual_ids: vec![],
        video_codec_preference: Default::default(),
        hevc_locked: false,
        ghost_pointer_enabled: false,
        vdd_unavailable_reason: None,
        session_id: id,
        peer_id: peer.peer_id.clone(),
        peer_name: peer.host_name.clone(),
        peer_ip: peer.tailscale_ip.to_string(),
        state: "connected".into(),
        view_only,
        quality,
        target_fps: match quality {
            QualityProfile::SharpText => 30,
            QualityProfile::LowBandwidth => 24,
            QualityProfile::Balanced | QualityProfile::Auto => 60,
        },
        active_monitor_id,
        monitors,
        active_desktop,
        open_monitor_ids: vec![],
        window_monitors: Vec::new(),
        reconnect_attempt: 0,
        reconnect_max: RECONNECT_MAX,
        reconnect_reason: None,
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

pub(crate) const BASE_EXTENSIONS: &[&str] = &[
    EXT_MULTI_MONITOR_STREAM,
    EXT_QUICK_ACTION_CHORD,
    EXT_FILE_TRANSFER,
    EXT_CLIPBOARD_IMAGE,
    EXT_CLIPBOARD_SYNC,
    EXT_SESSION_RESUME,
    EXT_DESKTOP_STATE,
    EXT_VIRTUAL_DISPLAY,
];

pub(crate) fn extensions() -> Vec<String> {
    BASE_EXTENSIONS.iter().map(|&s| String::from(s)).collect()
}

pub(crate) fn negotiated_extensions(offered: &[String]) -> Vec<String> {
    shared_base_extensions(BASE_EXTENSIONS, offered)
}

/// Extra extensions advertised by the viewer client. Kept strictly separate from
/// `inapp_host_extra_extensions()` so viewer-only capabilities can never leak into
/// the in-app fallback host. `videoHevc` is offered only when both HEVC and H.264
/// are supported (`hevc_supported && h264_supported`, H.264 is the mandatory
/// fallback rung); `audioOpus`/`quicTransport` are never offered.
pub(crate) fn viewer_extra_extensions(hevc_supported: bool, h264_supported: bool) -> Vec<String> {
    let mut extra: Vec<String> = vec![
        EXT_REMEMBER_DEVICE.into(),
        EXT_MOVE_WINDOW.into(),
        EXT_MOVE_FOREGROUND_WINDOW.into(),
        EXT_HOST_FILE_PICKER.into(),
        EXT_REMOTE_FILE_REVEAL.into(),
        EXT_REMOTE_FILE_HANDOFF.into(),
        EXT_DISPLAY_MODE.into(),
        EXT_HOST_CURTAIN.into(),
        EXT_HOST_PRIVACY_PAUSE.into(),
        EXT_GHOST_POINTER.into(),
        EXT_AUTH_TOTP_OTC.into(),
        EXT_HOST_CURSOR_STATE.into(),
        EXT_SUPPRESS_EDGE_SNAP.into(),
    ];
    if hevc_supported && h264_supported {
        extra.push(EXT_VIDEO_HEVC.into());
    }
    restrict_media_extensions(&extensions(), &mut extra);
    extra
}

/// `true` iff the host will draw this viewer's pointer pings.
pub(crate) fn ghost_pointer_negotiated(capabilities: &[String]) -> bool {
    capabilities.iter().any(|e| e == EXT_GHOST_POINTER)
}

/// `true` iff `videoHevc` was negotiated for the session's capability list.
pub(crate) fn hevc_negotiated(capabilities: &[String]) -> bool {
    capabilities.iter().any(|e| e == EXT_VIDEO_HEVC)
}

/// Extra extensions advertised by the in-app fallback host (`host.rs`).
/// Must never implicitly inherit viewer-only or service-only extensions
/// (such as `videoHevc`, `audioOpus`, or `quicTransport`). `ghostPointer` stays
/// service-only too: the overlay window lives in the service worker, and
/// advertising it here would make viewers send pings that nothing draws.
pub(crate) fn inapp_host_extra_extensions() -> Vec<String> {
    vec![
        EXT_REMEMBER_DEVICE.into(),
        EXT_MOVE_WINDOW.into(),
        EXT_MOVE_FOREGROUND_WINDOW.into(),
        EXT_HOST_FILE_PICKER.into(),
        EXT_REMOTE_FILE_REVEAL.into(),
        EXT_REMOTE_FILE_HANDOFF.into(),
        EXT_DISPLAY_MODE.into(),
        EXT_HOST_CURTAIN.into(),
        EXT_HOST_PRIVACY_PAUSE.into(),
        EXT_AUTH_TOTP_OTC.into(),
        EXT_HOST_CURSOR_STATE.into(),
        EXT_SUPPRESS_EDGE_SNAP.into(),
    ]
}

#[cfg(test)]
pub(crate) fn extra_extensions() -> Vec<String> {
    viewer_extra_extensions(false, false)
}

pub(crate) fn split_extensions(selected: &[String]) -> (Vec<String>, Vec<String>) {
    // Both lists are ordered. Resuming requires the original negotiated order.
    // Always partition against the static base/extra tables instead of a dynamic
    // advertised list so the 8/8 full base slot can never overflow.
    selected.iter().cloned().partition(|name| {
        let s = name.as_str();
        !is_extra_extension(s) && BASE_EXTENSIONS.contains(&s)
    })
}

fn negotiate_with(offered: &[String], extra: &[String], local_extra: Vec<String>) -> Vec<String> {
    let mut selected = negotiated_extensions(offered);
    let mut extras = local_extra;
    extras.retain(|e| extra.contains(e));
    restrict_window_move_extensions(&selected, &mut extras);
    restrict_file_extensions(&selected, &mut extras);
    restrict_media_extensions(&selected, &mut extras);
    restrict_display_extensions(&selected, &mut extras);
    selected.extend(extras);
    selected
}

pub(crate) fn negotiate_viewer(
    offered: &[String],
    extra: &[String],
    hevc_supported: bool,
    h264_supported: bool,
) -> Vec<String> {
    negotiate_with(
        offered,
        extra,
        viewer_extra_extensions(hevc_supported, h264_supported),
    )
}

pub(crate) fn negotiate_inapp_host(offered: &[String], extra: &[String]) -> Vec<String> {
    negotiate_with(offered, extra, inapp_host_extra_extensions())
}

#[cfg(test)]
pub(crate) fn negotiate(offered: &[String], extra: &[String]) -> Vec<String> {
    negotiate_viewer(offered, extra, false, false)
}

const HOST_DISABLED: &str = "[td:host.disabled] Host disabled";
const NO_AUTH_MODES: &str = "[td:auth.noModes] Connection declined";
const SIGN_IN_DATA: &str = "[td:auth.dataUnavailable] Connection declined";

// Hosts name some reasons with a fixed message. Any other text of a peer is never shown.
fn handshake_response(message: WireMessage) -> R<WireMessage> {
    match message {
        WireMessage::Error {
            code: ErrorCode::DesktopAccessDenied,
            message,
        } if message == "Screen capture unavailable" => {
            Err("[td:desktop.captureUnavailable] Interactive desktop unavailable".into())
        }
        WireMessage::Error {
            code: ErrorCode::PeerRejected,
            message,
        } if message == "Host disabled" => Err(HOST_DISABLED.into()),
        WireMessage::Error {
            code: ErrorCode::PeerRejected,
            message,
        } if message == "No authentication mode available" => Err(NO_AUTH_MODES.into()),
        WireMessage::Error {
            code: ErrorCode::Internal,
            message,
        } if message == crate::host::SIGN_IN_DATA_UNAVAILABLE => Err(SIGN_IN_DATA.into()),
        WireMessage::Error {
            code: ErrorCode::DesktopAccessDenied,
            ..
        } => Err("[td:desktop.unavailable] Interactive desktop unavailable".into()),
        WireMessage::Error {
            code: ErrorCode::PeerRejected,
            message,
        } if message == "Host already connected" => Err("Host already connected".into()),
        // Older hosts refuse a blocked peer with `Unauthorized`.
        WireMessage::Error {
            code: ErrorCode::PeerRejected | ErrorCode::Unauthorized,
            ..
        } => Err("Connection declined".into()),
        other => Ok(other),
    }
}

/// Only a real protocol mismatch may tell the user to compare app versions.
fn check_hello(protocol_version: u16, active_desktop: DesktopKind) -> R<()> {
    if protocol_version != PROTOCOL_VERSION {
        return Err("Host identity or authentication mode mismatch".into());
    }
    if active_desktop != DesktopKind::Default {
        return Err("[td:desktop.unavailable] Interactive desktop unavailable".into());
    }
    Ok(())
}

/// Picks the mode to authenticate with. The flag is `true` when a PIN attempt
/// fell back to host approval, in which case the PIN must not be sent.
fn resolve_auth_mode(requested: AuthMode, modes: &[AuthMode]) -> R<(AuthMode, bool)> {
    if modes == [AuthMode::SessionResume] {
        return Err("[td:session.reconnecting] Host is waiting for session recovery".into());
    }
    if modes.contains(&requested) {
        return Ok((requested, false));
    }
    // Approval is strictly safer than the PIN: someone at the host must accept.
    if requested == AuthMode::UnattendedPin && modes.contains(&AuthMode::HostApprovalPopup) {
        return Ok((AuthMode::HostApprovalPopup, true));
    }
    // A locked service host cannot check a grant until the desktop is back.
    // A PIN-only challenge says nothing about the validity of that grant.
    if matches!(
        requested,
        AuthMode::HostApprovalPopup | AuthMode::RememberedDevice
    ) && modes.contains(&AuthMode::UnattendedPin)
        && !modes.contains(&AuthMode::HostApprovalPopup)
    {
        return Err(
            "[td:auth.pinRequired] Host is on the lock/sign-in screen; connect with unattended PIN"
                .into(),
        );
    }
    Err(match requested {
        AuthMode::RememberedDevice => crate::device_access::REAUTHENTICATE,
        AuthMode::UnattendedPin => {
            "[td:auth.pinUnavailable] Unattended PIN is not allowed by this host"
        }
        _ => "[td:auth.modeUnavailable] Host does not allow this sign-in method",
    }
    .into())
}

pub(crate) const OTP_REQUIRED: &str =
    "[td:otp_required] 이 PC는 PIN과 6자리 OTP를 함께 입력해야 합니다";
pub(crate) const TOTP_ONLY_REQUIRED: &str =
    "[td:totp_only_required] 이 PC는 OTP 단독 접속으로 설정되어 있습니다";
pub(crate) const TOTP_UNSUPPORTED: &str =
    "[td:totp_unsupported] 상대 PC가 OTP 단독 접속을 지원하지 않습니다";
pub(crate) const OTC_UNAVAILABLE: &str =
    "[td:otc_unavailable] 상대 PC에 발급된 1회용 접속 코드가 없습니다";

/// Refuse before `AuthRequest` when the host's unattended sign-in policy cannot
/// be met with what the user typed. The launcher can then ask for the missing
/// factor without spending one of the host's rate-limited attempts.
/// Returns the modes that the request is resolved against.
fn unattended_preflight(
    requested: AuthMode,
    mut modes: Vec<AuthMode>,
    totp_required_with_pin: bool,
    one_time_code_active: bool,
    has_otp: bool,
) -> R<Vec<AuthMode>> {
    // A host waiting for session recovery reports that, whatever was requested.
    if modes == [AuthMode::SessionResume] {
        return Ok(modes);
    }
    let offers = |mode: AuthMode| modes.contains(&mode);
    match requested {
        AuthMode::UnattendedPin if !offers(AuthMode::UnattendedPin) => {
            if offers(AuthMode::TotpOnly) {
                return Err(TOTP_ONLY_REQUIRED.into());
            }
        }
        AuthMode::UnattendedPin if totp_required_with_pin && !has_otp => {
            return Err(OTP_REQUIRED.into());
        }
        AuthMode::TotpOnly if !offers(AuthMode::TotpOnly) => {
            return Err(TOTP_UNSUPPORTED.into());
        }
        AuthMode::OneTimeCode if !offers(AuthMode::OneTimeCode) => {
            if !one_time_code_active {
                return Err(OTC_UNAVAILABLE.into());
            }
            modes.push(AuthMode::OneTimeCode);
        }
        _ => {}
    }
    Ok(modes)
}

/// A missing or blank code is `None`. Anything else must be six digits. The
/// space that authenticator apps show between the two halves is ignored.
fn take_otp(code: &mut Option<Zeroizing<String>>) -> R<Option<Zeroizing<String>>> {
    let Some(raw) = code.take() else {
        return Ok(None);
    };
    let mut digits = Zeroizing::new(String::with_capacity(raw.len()));
    digits.extend(raw.chars().filter(|c| !c.is_whitespace()));
    if digits.is_empty() {
        return Ok(None);
    }
    if digits.len() != 6 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err("Invalid OTP".into());
    }
    Ok(Some(digits))
}

/// `ABCD-EFGH` as typed or pasted, reduced to its eight characters. The host
/// decides whether they are a code; this only keeps junk off the wire.
fn take_one_time_code(code: Option<Zeroizing<String>>) -> Option<Zeroizing<String>> {
    let raw = code?;
    let mut compact = Zeroizing::new(String::with_capacity(raw.len()));
    compact.extend(
        raw.chars()
            .filter(|c| !c.is_whitespace() && *c != '-')
            .map(|c| c.to_ascii_uppercase()),
    );
    (compact.len() == 8 && compact.bytes().all(|b| b.is_ascii_alphanumeric())).then_some(compact)
}

fn stage(app: &AppHandle, peer: &str, name: &str, secs: Option<u32>) {
    let mut payload = serde_json::json!({"peerId":peer,"stage":name});
    if let Some(secs) = secs {
        payload["timeoutSecs"] = secs.into();
    }
    let _ = app.emit_to("main", "tailnet://connect-stage", payload);
}

pub(crate) fn check_outbound_unlocked(state: &AppState, peer_id: &str) -> R<()> {
    if state
        .lock()?
        .prefs
        .locked_peer_ids
        .iter()
        .any(|id| id == peer_id.trim())
    {
        return Err("[td:peer.outboundLocked] Peer is locked for outbound connections".into());
    }
    Ok(())
}

struct ViewerCredentials {
    pin: Option<Zeroizing<String>>,
    otp: Option<Zeroizing<String>>,
}

fn viewer_credentials(
    request: &mut ConnectRequestDto,
    policy: &PeerTagPolicy,
    peer: &VerifiedPeer,
) -> R<ViewerCredentials> {
    crate::device_access::check_peer_tags(policy, peer, now_unix()?)?;
    let mut otp = None;
    let pin = match request.mode {
        AuthMode::SessionResume => return Err("Resume requires an existing session".into()),
        AuthMode::HostApprovalPopup | AuthMode::RememberedDevice => None,
        AuthMode::UnattendedPin => {
            otp = take_otp(&mut request.otp_code)?;
            Some(
                request
                    .pin
                    .take()
                    .filter(|p| {
                        (6..=64).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit())
                    })
                    .ok_or("Invalid PIN")?,
            )
        }
        AuthMode::TotpOnly => {
            otp = Some(take_otp(&mut request.otp_code)?.ok_or("Invalid OTP")?);
            None
        }
        AuthMode::OneTimeCode => {
            let typed = request
                .one_time_code
                .take()
                .filter(|code| !code.trim().is_empty())
                .or_else(|| request.pin.take());
            Some(take_one_time_code(typed).ok_or("Invalid one-time code")?)
        }
    };
    Ok(ViewerCredentials { pin, otp })
}

pub async fn connect(
    app: AppHandle,
    state: AppState,
    request: ConnectRequestDto,
) -> R<SessionInfoDto> {
    check_outbound_unlocked(&state, &request.peer_id)?;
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
            .map_err(|_| "Unverified peer".into())
    })
    .await?;
    if peer.peer_id != request.peer_id || peer.tailscale_ip != ip || peer.is_expired(now_unix()?) {
        return Err("Unverified peer".into());
    }
    reservation.bind_verified_peer(&peer)?;
    let proof = ViewerProof::Opening(&reservation);
    let bind = |p: &mut VerifiedPeer| proof.bind(p);
    let ViewerCredentials { mut pin, mut otp } =
        viewer_credentials(&mut request, &peer_tag_policy(&app).await?, &peer)?;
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
    let lang = crate::text::Lang::of(&app.state::<AppState>().lock()?.prefs.language);
    let handle = app.clone();
    let (expected, first_contact, peer) = blocking(move || {
        let (expected, first_contact) =
            storage::fingerprint(&handle, &copy, address, &peer, owner, lang)?;
        Ok((expected, first_contact, peer))
    })
    .await?;
    let peer = if first_contact {
        refresh_viewer_peer(&app, peer, proof, ViewerRefresh::Interim).await?
    } else {
        peer
    };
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
        Err(e @ TailnetError::Tls(_)) => return Err(e.to_string()),
        Err(e) => return Err(verification_error(&peer, e)),
    };
    verify_binding(&peer, &verified)?;
    let activation = ViewerRefresh::from_tls(&verified);
    let verified = require_bound_peer(&app, verified, bind).await?;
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
            extra_extensions: viewer_extra_extensions(
                request.hevc_supported,
                request.h264_supported,
            ),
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
        totp_required_with_pin,
        one_time_code_active,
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
    check_hello(protocol_version, active_desktop)?;
    let verified = if request.mode == AuthMode::RememberedDevice {
        // Do not open a grant using the local identity from before TLS if
        // either device changed while the peer was answering our hello.
        let (current, local) = refresh_peer_with_local_id(&verified).await?;
        if local != local_id {
            return Err("Peer identity changed".into());
        }
        let current = require_bound_peer(&app, current, bind).await?;
        check_outbound_unlocked(&state, &current.peer_id)?;
        current
    } else {
        refresh_viewer_peer(&app, verified, proof, ViewerRefresh::Interim).await?
    };
    let auth_modes = unattended_preflight(
        request.mode,
        auth_modes,
        totp_required_with_pin,
        one_time_code_active,
        otp.is_some(),
    )?;
    let (mode, fell_back_to_approval) = resolve_auth_mode(request.mode, &auth_modes)?;
    if fell_back_to_approval {
        // Zeroized on drop. Neither typed secret reaches the wire.
        pin = None;
        otp = None;
    }
    // Retain the host's order. The service and GUI advertise different orders.
    let allowed = negotiate_viewer(
        &offered,
        &extra,
        request.hevc_supported,
        request.h264_supported,
    );
    let selected: Vec<_> = offered
        .into_iter()
        .chain(extra)
        .filter(|e| allowed.contains(e))
        .collect();
    if monitors.is_empty() && !selected.iter().any(|e| e == EXT_VIRTUAL_DISPLAY) {
        return Err("No monitor".into());
    }
    let supports_remember = selected.iter().any(|e| e == EXT_REMEMBER_DEVICE);
    let mut view_only_limit = mode == AuthMode::HostApprovalPopup && request.view_only;
    if mode == AuthMode::RememberedDevice {
        if !supports_remember || first_contact {
            return Err(crate::device_access::REAUTHENTICATE.into());
        }
        // Only read the credential after TLS, the verified peer, and the host's
        // advertised fingerprint and authentication modes have all matched.
        let (secret, restricted) = crate::device_access::proof(
            &path,
            &verified,
            local_id.as_deref(),
            &expected,
            request.view_only,
            now_unix()?,
        )?;
        pin = Some(secret);
        view_only_limit = restricted;
    }
    storage::remember(&path, &expected, first_contact)?;
    let quality = match request.quality {
        Some(profile) => profile,
        None => state.lock()?.prefs.default_quality,
    };
    let mut info = info(
        reservation.id.clone(),
        &verified,
        monitors,
        active_desktop,
        request.view_only,
        quality,
    )?;
    info.capabilities = selected;
    info.ghost_pointer_enabled = ghost_pointer_negotiated(&info.capabilities);
    if fell_back_to_approval {
        // Tell the launcher why it now waits for the host before asking the host.
        stage(&app, &request.peer_id, "approvalRequired", Some(30));
    }
    // A host that did not negotiate the extension never receives an OTP field.
    let sends_otp =
        mode == AuthMode::TotpOnly || info.capabilities.iter().any(|e| e == EXT_AUTH_TOTP_OTC);
    write(
        &mut stream,
        WireMessage::AuthRequest {
            mode,
            pin_or_token: pin.map(|mut p| std::mem::take(&mut *p)),
            requester_label: String::new(),
            otp_code: otp
                .filter(|_| sends_otp)
                .map(|mut code| std::mem::take(&mut *code)),
        },
    )
    .await?;
    stage(
        &app,
        &request.peer_id,
        if mode == AuthMode::HostApprovalPopup {
            "approvalSent"
        } else if mode == AuthMode::RememberedDevice {
            "rememberVerifying"
        } else {
            "pinVerifying"
        },
        Some(if mode == AuthMode::HostApprovalPopup {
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
            if mode == AuthMode::RememberedDevice && *status != AuthStatus::Accepted =>
        {
            return Err(crate::device_access::REAUTHENTICATE.into());
        }
        WireMessage::AuthResponse {
            remember_until_unix,
            ..
        } if supports_remember => *remember_until_unix,
        _ => None,
    };
    let (remote_id, ticket, host_view) = reconnect::accepted(response, &info.capabilities)?;
    let verified = refresh_viewer_peer(&app, verified, proof, activation).await?;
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
    let mut session = open_session(&mut info, host_view, view_only_limit, tx, stop)?;
    // A view the owner may lift later must not shrink the grant offered here.
    let offered_view = request.view_only || session.remember.view_only;
    if supports_remember
        && (remember_until.is_some()
            || info
                .capabilities
                .iter()
                .any(|name| name == EXT_DESKTOP_STATE))
    {
        session.remember.set_offer(
            mode,
            &verified,
            local_id.as_deref(),
            &expected,
            remember_until,
            offered_view,
        );
    }
    let open_timeout = if session.remember.has_offer() { 55 } else { 15 };
    session.awaiting_initial_window_until =
        Some(tokio::time::Instant::now() + Duration::from_secs(10));
    session.clipboard = Some(clip_tx);
    let (request, requested) = oneshot::channel();
    session.request_reconnect = Some(request);
    session.remote_id = remote_id;
    session.peer = Some(verified.clone());
    session.endpoint = Some((address, expected));
    let motion = session.motion.clone();
    let savings = {
        let inner = state.lock()?;
        session.configure_viewer_savings(inner.prefs.minimize_power_save);
        inner.prefs.minimize_power_save
    };
    reservation.activate(session)?;
    // Activation takes its own lock. Catch a preference commit that missed this viewer.
    {
        let mut inner = state.lock()?;
        let current = inner.prefs.minimize_power_save;
        if current != savings {
            if let Some(viewer) = inner.viewers.get_mut(&info.session_id) {
                viewer.configure_viewer_savings(current);
            }
        }
    }
    stage(&app, &info.peer_id, "opening", Some(open_timeout));
    session_changed(&app, &info);
    let id = info.session_id.clone();
    let guard_app = app.clone();
    let guard_id = id.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(open_timeout.into())).await;
        let state = guard_app.state::<AppState>();
        loop {
            let pending = {
                let Ok(inner) = state.lock() else { return };
                let Ok(s) = inner.viewer(&guard_id) else {
                    return;
                };
                if !s.window_monitors.is_empty() {
                    return;
                }
                s.awaiting_initial_window_until
            };
            // A first subscription timeout can extend grace beyond open_timeout.
            if let Some(until) = pending.filter(|until| *until > tokio::time::Instant::now()) {
                tokio::time::sleep_until(until).await;
            } else {
                crate::commands::finish(&guard_app, &guard_id);
                return;
            }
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
        tagged: tagged_assembler(hevc_negotiated(&info.capabilities)),
    };
    tokio::spawn(reconnect::supervise(
        app,
        id,
        link,
        capabilities,
        local_id,
        stopped,
    ));
    Ok(info)
}

/// Settle the view mode before anything is shown. `info.view_only` arrives as
/// the user's choice and `view_only_limit` as the limit already known here; the
/// host's report can only narrow them. A silent host is asked instead.
fn open_session(
    info: &mut SessionInfoDto,
    host_view: Option<HostView>,
    mut view_only_limit: bool,
    tx: mpsc::Sender<WireMessage>,
    stop: oneshot::Sender<()>,
) -> R<Session> {
    if let Some(view) = host_view {
        view.restrict(&mut info.view_only, &mut view_only_limit);
    }
    let mut session = Session::new(info.clone(), Some(tx), stop);
    session.remember.view_only = view_only_limit;
    if host_view.is_none() {
        session.probe_control()?;
    }
    Ok(session)
}

pub(crate) fn first_clipboard_image_chunk(wire: &[u8]) -> bool {
    wire.get(CLIPBOARD_IMAGE_OFFSET_POS..CLIPBOARD_IMAGE_OFFSET_POS + 4) == Some(&[0; 4])
}

fn split_clipboard_image_wire_frame(
    wire: Zeroizing<Vec<u8>>,
    max_chunk_bytes: usize,
    out: &mut VecDeque<Zeroizing<Vec<u8>>>,
) {
    let header_end = FRAME_HEADER_LEN + CLIPBOARD_IMAGE_ENVELOPE_LEN;
    if max_chunk_bytes == 0
        || !is_clipboard_image_frame(&wire)
        || wire.len() <= header_end.saturating_add(max_chunk_bytes)
    {
        out.push_back(wire);
        return;
    }
    let orig_offset = u32::from_be_bytes([
        wire[CLIPBOARD_IMAGE_OFFSET_POS],
        wire[CLIPBOARD_IMAGE_OFFSET_POS + 1],
        wire[CLIPBOARD_IMAGE_OFFSET_POS + 2],
        wire[CLIPBOARD_IMAGE_OFFSET_POS + 3],
    ]);
    let data = &wire[header_end..];
    let mut sub_chunks = Vec::with_capacity(data.len().div_ceil(max_chunk_bytes));
    for (index, part) in data.chunks(max_chunk_bytes).enumerate() {
        let Some(delta) = index
            .checked_mul(max_chunk_bytes)
            .and_then(|v| u32::try_from(v).ok())
        else {
            out.push_back(wire);
            return;
        };
        let Some(sub_offset) = orig_offset.checked_add(delta) else {
            out.push_back(wire);
            return;
        };
        let Some(body_len) = CLIPBOARD_IMAGE_ENVELOPE_LEN
            .checked_add(part.len())
            .and_then(|v| u32::try_from(v).ok())
        else {
            out.push_back(wire);
            return;
        };
        let mut sub = Zeroizing::new(Vec::with_capacity(header_end + part.len()));
        sub.extend_from_slice(&wire[..header_end]);
        sub[8..12].copy_from_slice(&body_len.to_be_bytes());
        sub[CLIPBOARD_IMAGE_OFFSET_POS..CLIPBOARD_IMAGE_OFFSET_POS + 4]
            .copy_from_slice(&sub_offset.to_be_bytes());
        sub.extend_from_slice(part);
        sub_chunks.push(sub);
    }
    out.extend(sub_chunks);
}

// The clipboard frame being written, as chunks small enough for input to preempt.
#[derive(Default)]
struct ClipUpload {
    chunks: VecDeque<Zeroizing<Vec<u8>>>,
    flushed: Option<clipboard::Flushed>,
}

impl ClipUpload {
    fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    // Only called between frames, so a fence (an empty wire) marks everything before it
    // as already flushed.
    fn load(&mut self, (wire, flushed): clipboard::Outgoing) {
        self.flushed = flushed;
        if wire.is_empty() {
            self.signal();
        } else {
            split_clipboard_image_wire_frame(
                wire,
                VIEWER_CLIPBOARD_IMAGE_CHUNK_BYTES,
                &mut self.chunks,
            );
        }
    }

    fn signal(&mut self) {
        if let Some(flushed) = self.flushed.take() {
            flushed.raise();
        }
    }

    async fn write_next(&mut self, writer: &mut (impl AsyncWrite + Unpin)) -> R<bool> {
        let Some(chunk) = self.chunks.pop_front() else {
            return Ok(false);
        };
        // write_frame flushes the TLS stream before it returns.
        write_frame(writer, &chunk).await?;
        if self.chunks.is_empty() {
            self.signal();
        }
        Ok(true)
    }
}

#[derive(Default)]
struct ViewerProbes {
    pending: VecDeque<(u64, Instant)>,
}

impl ViewerProbes {
    fn ping(&mut self, now: Instant) -> WireMessage {
        // Hosts send unsolicited whole-second Pongs. Keep IDs distinct across sockets.
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let timestamp_ms = NEXT.fetch_add(1000, Ordering::Relaxed);
        if self.pending.len() == 4 {
            self.pending.pop_front();
        }
        self.pending.push_back((timestamp_ms, now));
        WireMessage::Ping { timestamp_ms }
    }

    fn pong(&mut self, echo: u64, now: Instant) -> Option<u32> {
        let index = self.pending.iter().position(|&(id, _)| id == echo)?;
        let elapsed = now.checked_duration_since(self.pending[index].1)?;
        // A newer echo supersedes every older outstanding measurement.
        self.pending.drain(..=index);
        (elapsed < Duration::from_secs(6)).then(|| elapsed.as_millis().max(1) as u32)
    }
}

#[cfg(test)]
pub(crate) async fn viewer_write_with<T>(
    rx: mpsc::Receiver<WireMessage>,
    motion: Arc<PointerMotion>,
    frames: mpsc::Receiver<T>,
    writer: &mut (impl AsyncWrite + Unpin),
    dispatch: impl Fn(&WireMessage) -> bool,
    into_wire: impl FnMut(T) -> Option<clipboard::Outgoing>,
) -> R<()> {
    let probes = Mutex::default();
    viewer_write_tracked(
        rx,
        motion,
        frames,
        writer,
        move |message| std::future::ready(Ok(dispatch(&message).then_some(message))),
        into_wire,
        &probes,
    )
    .await
}

async fn viewer_write_tracked<T, F: Future<Output = R<Option<WireMessage>>>>(
    mut rx: mpsc::Receiver<WireMessage>,
    motion: Arc<PointerMotion>,
    mut frames: mpsc::Receiver<T>,
    writer: &mut (impl AsyncWrite + Unpin),
    mut dispatch: impl FnMut(WireMessage) -> F,
    mut into_wire: impl FnMut(T) -> Option<clipboard::Outgoing>,
    probes: &Mutex<ViewerProbes>,
) -> R<()> {
    let mut heartbeat = interval(Duration::from_millis(1500));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut clip = ClipUpload::default();
    // Pointer motion outranks clipboard uploads, but continuous motion must
    // not starve them forever: after MOTION_BURST_BEFORE_CLIPBOARD motion
    // frames, one waiting clipboard chunk goes first.
    let mut motion_streak = 0usize;
    // The future owns its message and lives only as long as this writer.
    // Continue sending heartbeats and input while enrollment is checked.
    let mut consent = std::pin::pin!(None::<F>);
    // The viewer admits an upload after queuing AckState on the control channel.
    // Snapshot that channel *after* taking the frame: even a biased select can
    // poll it just before the ACK arrives. Later controls must not starve the image.
    let mut pending = None;
    loop {
        if motion_streak >= MOTION_BURST_BEFORE_CLIPBOARD && pending.is_none() {
            if clip.is_empty() {
                match frames.try_recv() {
                    Ok(frame) => pending = Some((frame, rx.len())),
                    Err(mpsc::error::TryRecvError::Empty) => {}
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        return Err("Clipboard sender closed".into());
                    }
                }
            } else if clip.write_next(writer).await? {
                motion_streak = 0;
                continue;
            }
        }
        if let Some((frame, _)) = pending.take_if(|(_, before)| *before == 0) {
            // Consent or the layout can change while those controls are written.
            if let Some(frame) = into_wire(frame) {
                clip.load(frame);
                if clip.write_next(writer).await? {
                    motion_streak = 0;
                }
            }
            continue;
        }
        let msg = tokio::select! {
            biased;
            checked = async { consent.as_mut().as_pin_mut().unwrap().await }, if consent.is_some() => {
                consent.set(None);
                if let Some(message) = checked? {
                    write(writer, message).await?;
                }
                continue;
            }
            _=heartbeat.tick()=>{
                probes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .ping(Instant::now())
            }
            msg=rx.recv()=>{
                let msg = msg.ok_or("Sender closed")?;
                if let Some((_, before)) = &mut pending {
                    *before -= 1;
                }
                msg
            }
            _=motion.ready.notified(), if pending.is_none()=>{
                let Some(event) = motion.take() else { continue };
                motion_streak = motion_streak.saturating_add(1);
                WireMessage::Input(event)
            }
            _=std::future::ready(()), if !clip.is_empty()=>{
                if clip.write_next(writer).await? {
                    motion_streak = 0;
                }
                continue;
            }
            frame=frames.recv(), if clip.is_empty() && pending.is_none()=>{
                pending = Some((frame.ok_or("Clipboard sender closed")?, rx.len()));
                continue;
            }
        };
        let msg = match msg {
            WireMessage::RememberDevice { .. } => {
                if consent.is_none() {
                    consent.set(Some(dispatch(msg)));
                }
                continue;
            }
            WireMessage::WindowMove { .. } => {
                let Some(approved) = dispatch(msg).await? else {
                    continue;
                };
                approved
            }
            other => other,
        };
        write(writer, msg).await?;
    }
}

#[cfg(test)]
pub(crate) async fn viewer_write(
    rx: mpsc::Receiver<WireMessage>,
    motion: Arc<PointerMotion>,
    frames: clipboard::Frames,
    writer: &mut (impl AsyncWrite + Unpin),
    dispatch: impl Fn(&WireMessage) -> bool,
) -> R<()> {
    viewer_write_with(
        rx,
        motion,
        frames,
        writer,
        dispatch,
        clipboard::QueuedFrame::into_outgoing,
    )
    .await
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
async fn peer_tag_policy_slow_consent_keeps_the_writer_live_and_ack_first() {
    let (mut writer, mut reader) = tokio::io::duplex(4096);
    let (queue, outgoing) = mpsc::channel(3);
    let (_keep_clip, frames) = clipboard::channel();
    let consent = WireMessage::RememberDevice { digest: [7; 32] };
    let ack = WireMessage::AckState { epoch: 2 };
    let keyframe = WireMessage::SessionControl(ControlCommand::RequestKeyframe);
    for msg in [&ack, &consent, &keyframe] {
        queue.try_send(msg.clone()).unwrap();
    }
    let task = tokio::spawn(async move {
        viewer_write_tracked(
            outgoing,
            Arc::default(),
            frames,
            &mut writer,
            |message| async move {
                tokio::time::sleep(Duration::from_secs(5)).await;
                Ok(Some(message))
            },
            clipboard::QueuedFrame::into_outgoing,
            &Mutex::default(),
        )
        .await
    });
    let start = tokio::time::Instant::now();
    for expected in [ack, keyframe, consent] {
        loop {
            let frame = packet(&mut reader, 1024).await.unwrap();
            let message = decode_wire_message(&frame).unwrap().0;
            assert!(start.elapsed() <= Duration::from_secs(5));
            if matches!(message, WireMessage::Ping { .. }) {
                continue;
            }
            assert_eq!(message, expected);
            let checked = matches!(message, WireMessage::RememberDevice { .. });
            assert_eq!(start.elapsed() >= Duration::from_secs(5), checked);
            break;
        }
    }
    task.abort();
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn denied_deferred_enrollment_never_transmits_a_device_digest() {
    let (queue, outgoing) = mpsc::channel(1);
    let (_keep_clip, frames) = clipboard::channel();
    queue
        .try_send(WireMessage::RememberDevice { digest: [7; 32] })
        .unwrap();
    drop(queue);
    let peer = test_peer();
    let policy = PeerTagPolicy {
        network: peer.tailnet_name.clone(),
        dns_suffix: peer.tag_dns_suffix().into(),
        tags: vec!["tag:ops".into()],
        ..Default::default()
    };
    let mut wire = Vec::new();
    let result = viewer_write_tracked(
        outgoing,
        Arc::default(),
        frames,
        &mut wire,
        |message| async {
            crate::device_access::check_peer_tags(&policy, &peer, now_unix()?)?;
            Ok(Some(message))
        },
        clipboard::QueuedFrame::into_outgoing,
        &Mutex::default(),
    )
    .await;
    assert_eq!(result.unwrap_err(), crate::device_access::TAG_NOT_ALLOWED);
    let mut sent = wire.as_slice();
    while !sent.is_empty() {
        let frame = packet(&mut sent, 1024).await.unwrap();
        assert!(matches!(
            decode_wire_message(&frame).unwrap().0,
            WireMessage::Ping { .. }
        ));
    }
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
// The same loop re-sends codec downgrade reports as soon as `outbound_retry_after` elapses.
async fn retry_keyframes(app: &AppHandle, id: &str) -> R<()> {
    let state = app.state::<AppState>();
    let mut sleep_for = Duration::from_millis(500);
    loop {
        tokio::time::sleep(sleep_for).await;
        let now = std::time::Instant::now();
        let mut inner = state.lock()?;
        let session = inner.session(id)?;
        session.retry_keyframe();
        session.flush_codec_feedback(now);
        sleep_for = session
            .codec_feedback
            .retry_after(now)
            .map_or(Duration::from_millis(500), |d| {
                d.clamp(Duration::from_millis(10), Duration::from_millis(500))
            });
    }
}

// Use the same termination rules while restoring monitors and while streaming.
// Never treat a peer's arbitrary reason text as a local transport error.
fn host_termination(message: &WireMessage) -> Option<R<()>> {
    match message {
        WireMessage::SessionControl(ControlCommand::Disconnect { reason }) => {
            Some(if reason == HOST_RESTARTING {
                Err(HOST_RESTARTING.into())
            } else {
                Ok(())
            })
        }
        WireMessage::Error {
            code: ErrorCode::PeerRejected,
            ..
        } => Some(Err("Connection declined".into())),
        // Older hosts used Unauthorized for both rejection and individual
        // operation failures. Keep the latter local to that operation.
        WireMessage::Error {
            code: ErrorCode::Unauthorized,
            message,
        } if message == "Connection declined" => Some(Err("Connection declined".into())),
        _ => None,
    }
}

async fn viewer_read(
    app: &AppHandle,
    id: &str,
    reader: &mut (impl AsyncRead + Unpin),
    tagged: MultiMonitorChunkAssembler,
    probes: &Mutex<ViewerProbes>,
) -> R<()> {
    // Clipboard decoding and Win32 contention must not hold up video or heartbeats.
    let inbox = clipboard::Inbox::default();
    tokio::select! {
        result=read_packets(app,id,reader,&inbox,tagged,probes)=>result,
        _=async {
            loop {
                clipboard::receive_viewer(app, id, inbox.next().await).await;
            }
        }=>unreachable!()
    }
}

async fn read_packets(
    app: &AppHandle,
    id: &str,
    reader: &mut (impl AsyncRead + Unpin),
    inbox: &clipboard::Inbox,
    mut tagged: MultiMonitorChunkAssembler,
    probes: &Mutex<ViewerProbes>,
) -> R<()> {
    let state = app.state::<AppState>();
    let (multi, sync, images, remember, moves, desktop_held, cursor_state, hevc) = {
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
            supported(EXT_HOST_CURSOR_STATE),
            hevc_negotiated(&session.info.capabilities),
        )
    };
    // HEVC is accepted only for sessions that negotiated videoHevc (Fail-Closed).
    let mut assembler = single_assembler(hevc);
    tagged.set_hevc_allowed(hevc);
    let discard_video = |error, frame| {
        discard_failed_video(
            &state,
            id,
            multi,
            error,
            frame,
            tailnet_desk_capture::memory::allocation_failed,
        )
    };
    let (mut paused, mut privacy_epoch, partial_picture) = {
        let inner = state.lock()?;
        let session = inner.viewer(id)?;
        (
            session.info.privacy_paused,
            session.display_epoch,
            session.partial_picture.clone(),
        )
    };
    let mut clipboard_images = (sync && images).then(clipboard::ViewerImages::new);
    loop {
        let next = viewer_packet(reader, MAX_FRAME_PAYLOAD_BYTES, Some(multi));
        let Some(bytes) = timeout(VIEWER_IDLE, next)
            .await
            .map_err(|_| HEARTBEAT_LOST)??
        else {
            continue;
        };
        if is_clipboard_image_frame(&bytes) {
            if let Some(images) = clipboard_images.as_mut() {
                if let Some(item) = images.push(&state, id, &bytes) {
                    inbox.push(item);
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
            let complete = match complete {
                Ok(complete) => complete,
                Err(error) => {
                    drop(bytes);
                    let dropped = if multi {
                        tagged.take_dropped_frame()
                    } else {
                        assembler.take_dropped_frame()
                    };
                    discard_video(error, dropped)?;
                    continue;
                }
            };
            if complete.is_none() {
                partial_picture.notify_waiters();
            }
            if let Some(frame) = complete {
                let mid = frame.monitor_id;
                {
                    let mut inner = state.lock()?;
                    let Some(s) = video_target(&mut inner, id, &frame, multi)? else {
                        continue;
                    };
                    if !s.admit_frame(&frame, received)? {
                        continue;
                    }
                }
                // Encoding copies the whole frame, so never do it under the state lock.
                // For an unfragmented wire packet already validated above, strip the
                // TNDK header in place instead of allocating and re-encoding a copy.
                let data = match bytes.take_unfragmented_video_payload() {
                    Some(raw) => raw,
                    None => match encode_video_payload(&frame) {
                        Ok(data) => data,
                        Err(error) => {
                            discard_video(error, Some(frame))?;
                            continue;
                        }
                    },
                };
                let notify = {
                    let mut inner = state.lock()?;
                    // A window command can change the layout while unlocked.
                    let Some(s) = video_target(&mut inner, id, &frame, multi)? else {
                        continue;
                    };
                    s.queue_received_and_claim_notify(
                        mid,
                        frame.sequence,
                        frame.is_keyframe,
                        data,
                        received,
                    )?
                };
                if let Some((label, claim)) = notify {
                    let _ = frame_ready(app, id, &frame, label, claim);
                }
            }
            continue;
        }
        let Some(message) = session_message(&bytes)? else {
            continue;
        };
        if let Some(result) = host_termination(&message) {
            return result;
        }
        match message {
            WireMessage::HostCursorState {
                monitor_id,
                baked_in_video,
                shape,
            } if cursor_state => {
                let event = {
                    let mut inner = state.lock()?;
                    display::cursor_event(
                        inner.session(id)?,
                        cursor_state,
                        paused,
                        monitor_id,
                        baked_in_video,
                        shape,
                    )?
                };
                if let Some((owner, payload)) = event {
                    let _ = app.emit_to(owner, display::CURSOR_EVENT, payload);
                }
            }
            msg @ (WireMessage::DisplayModes { .. }
            | WireMessage::DisplayModeResult { .. }
            | WireMessage::HostCurtainState { .. }
            | WireMessage::HostPrivacyState { .. }) => {
                if let Some(value) = display::feature(app, id, msg, &mut privacy_epoch)? {
                    paused = value;
                    assembler = single_assembler(hevc);
                    tagged = tagged_assembler(hevc);
                    if let Some(images) = clipboard_images.as_mut() {
                        images.clear();
                    }
                }
            }
            msg @ (WireMessage::DesktopStateChanged { .. }
            | WireMessage::MonitorLayoutChanged { .. }
            | WireMessage::StateBarrier { .. }
            | WireMessage::VirtualDisplayResult { .. }) => {
                let (video, clipboard) = display::apply(app, id, msg).await?;
                if video {
                    assembler = single_assembler(hevc);
                    tagged = tagged_assembler(hevc);
                }
                if let Some(images) = clipboard_images.as_mut().filter(|_| clipboard) {
                    images.clear();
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
            WireMessage::Pong { timestamp_ms } => {
                let now = Instant::now();
                let sample = probes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .pong(timestamp_ms, now);
                if let Some(ms) = sample {
                    state.lock()?.session(id)?.observe_viewer_rtt(now, ms);
                }
            }
            WireMessage::ActiveMonitors {
                monitor_ids,
                cause,
                code,
            } if multi => {
                let removed = {
                    let mut inner = state.lock()?;
                    let s = inner.session(id)?;
                    active_monitors(s, &mut tagged, &monitor_ids, cause, code)?
                };
                let Some(removed) = removed else { continue };
                if cause == MonitorChangeCause::Removed {
                    for mid in removed {
                        crate::viewer::removed(app, id, mid);
                    }
                }
                display::emit_desktop(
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
                        inbox.push(item);
                    }
                }
            }
            WireMessage::ClipboardFiles { .. } => continue,
            msg @ (WireMessage::FileOffer { .. }
            | WireMessage::FileAccept { .. }
            | WireMessage::FileCancel { .. }
            | WireMessage::RevealReceivedFileResult { .. }
            | WireMessage::HandOffReceivedFileResult { .. }
            | WireMessage::FileComplete { .. }) => {
                if crate::files::handle(app, id, msg).is_err() {
                    tracing::warn!("File transfer response rejected");
                }
            }
            WireMessage::Error {
                code: ErrorCode::CaptureUnavailable,
                ..
            } if multi => {
                if let Some(reply) = state.lock()?.session(id)?.take_change() {
                    let _ = reply.send(Err(ChangeError::LayoutUnavailable));
                }
            }
            WireMessage::Error { ref message, .. }
                if clipboard::pull_refused(&mut *state.lock()?, id, message) => {}
            WireMessage::Error { code, message } => {
                let probe = state.take_view_probe(id, code, &message)?;
                if let Some(info) = state.control_refused(id, code, &message)? {
                    session_changed(app, &info);
                }
                if probe {
                    continue;
                }
                // Never show text of the other PC that this list does not know.
                let safe_message = [
                    "SoftwareSASGeneration policy is not enabled",
                    "SAS unavailable for this session",
                    "Ctrl+Alt+Del could not be sent",
                    PICTURE_STALLED,
                ]
                .into_iter()
                .find(|known| message == *known)
                .unwrap_or("Remote operation rejected");
                let _ = app.emit(
                    "tailnet://service-alert",
                    serde_json::json!({"level":"warning","code":code,"message":safe_message,"sessionId":id}),
                );
            }
            _ => return Err("Session ended".into()),
        }
    }
}

fn active_monitors(
    s: &mut Session,
    tagged: &mut MultiMonitorChunkAssembler,
    monitor_ids: &[u32],
    cause: MonitorChangeCause,
    code: Option<ErrorCode>,
) -> R<Option<Vec<u32>>> {
    if s.info.state == "reconnecting" {
        return Err(crate::viewer::SUBSCRIPTION_TIMEOUT.into());
    }
    s.prune_stale_monitor_replies();
    if s.info.privacy_paused
        || s.desktop_held.get()
        || (s.restore_subscription && s.change.is_none() && cause == MonitorChangeCause::Applied)
        || (s.change.is_none() && cause == MonitorChangeCause::Rejected)
    {
        if s.change.is_none() && cause != MonitorChangeCause::Removed {
            s.consume_stale_monitor_reply();
        }
        return Ok(None);
    }
    // Matching IDs can complete the current request immediately. A second,
    // identical Applied can still use the allowance for the retired request.
    let stale = cause == MonitorChangeCause::Applied
        && (s.change.is_none()
            || (s.stale_monitor_replies > 0
                && !s.change_ids.is_empty()
                && monitor_ids != s.change_ids.as_slice()));
    if stale {
        if s.stale_monitor_replies == 0 {
            return Err("Unexpected monitor response".into());
        }
        s.validate_ids(monitor_ids)?;
        s.consume_stale_monitor_reply();
        if monitor_ids == s.subscribed {
            return Ok(None);
        }
        // FIFO makes this the host's current selection even if the window
        // operation that requested it was retired by a layout boundary.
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
    s.apply_subscription(monitor_ids.to_vec())?;
    if cause == MonitorChangeCause::Removed {
        s.info
            .monitors
            .retain(|monitor| !removed.contains(&monitor.id));
    } else if !stale {
        let reply = s.take_change().ok_or("Unexpected monitor response")?;
        let _ = reply.send(if cause == MonitorChangeCause::Applied {
            Ok(monitor_ids.to_vec())
        } else {
            Err(ChangeError::Rejected(code))
        });
    }
    Ok(Some(removed))
}

// The assembler only hands back metadata after validating the entire picture,
// including any chunks received after allocation failed. No other wire error
// can safely be skipped, even when the viewer is already under pressure.
fn discard_failed_video(
    state: &AppState,
    id: &str,
    multi: bool,
    error: ProtocolError,
    frame: Option<EncodedFrame>,
    report_pressure: impl FnOnce(),
) -> R<()> {
    let Some(mut frame) = frame.filter(|_| error.is_video_allocation_failure()) else {
        return Err(error.to_string());
    };
    // IPC encoding can fail while we still hold a large decoded wire frame.
    // Release it and signal cache eviction before taking the session lock.
    frame.payload = Vec::new();
    frame.rects = Vec::new();
    report_pressure();
    let mut inner = state.lock()?;
    if let Some(s) = video_target(&mut inner, id, &frame, multi)? {
        s.video_allocation_failed(Some(frame.monitor_id))?;
    }
    Ok(())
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
    // The primary stream starts before the first viewer window owns it.
    if !s.first_video_received {
        s.first_video_received = true;
        s.notify_display();
    }
    Ok(Some(s))
}

/// Every (re)creation point must go through these so HEVC acceptance always
/// matches the session's `videoHevc` negotiation (Fail-Closed when absent).
pub(crate) fn single_assembler(hevc: bool) -> FrameChunkAssembler {
    FrameChunkAssembler::new(MAX_ASSEMBLED_BYTES).with_hevc(hevc)
}

pub(crate) fn tagged_assembler(hevc: bool) -> MultiMonitorChunkAssembler {
    MultiMonitorChunkAssembler::default().with_hevc(hevc)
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

    #[test]
    fn unfragmented_video_packet_reuses_buffer_with_exact_viewer_payload() {
        let frame = EncodedFrame {
            sequence: 7,
            monitor_id: 2,
            width: 4,
            height: 2,
            timestamp_ms: 99,
            codec: VideoCodec::H264AnnexB,
            is_keyframe: true,
            rects: Vec::new(),
            payload: vec![0, 0, 0, 1, 0x65, 0x88, 0x84],
        };
        let wire = encode_encoded_frame(&frame).unwrap();
        let expected = encode_video_payload(&frame).unwrap();
        let reused = Packet::new(wire.clone())
            .take_unfragmented_video_payload()
            .unwrap();
        assert_eq!(reused, expected);

        let mut chunked = wire;
        chunked[7] = FRAME_FLAG_CHUNK_LAST;
        assert!(Packet::new(chunked)
            .take_unfragmented_video_payload()
            .is_none());

        let control = encode_wire_message(&WireMessage::Ping { timestamp_ms: 1 }).unwrap();
        assert!(Packet::new(control)
            .take_unfragmented_video_payload()
            .is_none());
    }

    #[tokio::test]
    async fn viewer_writer_clears_without_realloc_after_partial_write() {
        let (tx, mut rx) = tokio::io::duplex(64);
        let mut writer = ViewerWriter::new(tx);
        let payload = vec![0x42u8; 100];
        let written = writer.write(&payload).await.unwrap();
        assert_eq!(written, 64);
        assert_eq!(writer.rest.len(), 36);
        let cap = writer.rest.capacity();
        assert!(cap >= 36);

        let mut drained = [0u8; 64];
        rx.read_exact(&mut drained).await.unwrap();
        let rest_written = writer.write(&payload[written..]).await.unwrap();
        assert_eq!(rest_written, 36);
        assert!(writer.rest.is_empty());
        assert_eq!(writer.rest.capacity(), cap);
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
    fn first_complete_video_notifies_before_window_registration() {
        let state = AppState::default();
        let mut inner = state.lock().unwrap();
        let s = test_session();
        let mut updates = s.display_sync.subscribe();
        assert!(s.info.open_monitor_ids.is_empty());
        inner.viewers.insert("viewer".into(), s);
        for seq in 1..=2 {
            let _ = video_target(&mut inner, "viewer", &frame(seq, 1, true), true)
                .unwrap()
                .unwrap();
            assert_eq!(updates.has_changed().unwrap(), seq == 1);
            updates.borrow_and_update();
        }
        let s = inner.session("viewer").unwrap();
        s.suspend_viewer(1);
        assert!(!s.first_video_received);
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
        viewer_packet(&mut wire, MAX_FRAME_PAYLOAD_BYTES, Some(multi)).await
    }

    #[tokio::test]
    async fn mismatched_fragments_are_rejected_before_reading_or_discarding_video() {
        for multi in [false, true] {
            let mut packet = declared(72);
            packet[7] = FRAME_FLAG_CHUNKED | if multi { 0 } else { FRAME_FLAG_MONITOR_TAGGED };
            packet.resize(FRAME_HEADER_LEN + 72, 0);
            let mut reader = packet.as_slice();
            let result = viewer_packet(&mut reader, MAX_FRAME_PAYLOAD_BYTES, Some(multi)).await;
            assert_eq!(result.err().unwrap(), "Invalid frame");
            assert_eq!(reader.len(), 72);
            assert!(read(&packet, !multi).await.unwrap().is_some());
        }
    }

    #[tokio::test]
    async fn negotiated_video_length_is_rejected_before_the_body_is_read() {
        let mut wire = declared(MAX_TAGGED_VIDEO_BYTES + 1);
        wire.resize(FRAME_HEADER_LEN + MAX_TAGGED_VIDEO_BYTES + 1, 0);
        let mut reader = wire.as_slice();
        let result = viewer_packet(&mut reader, MAX_FRAME_PAYLOAD_BYTES, Some(true)).await;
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
                let packet = viewer_packet(&mut reader, MAX_FRAME_PAYLOAD_BYTES, Some(true))
                    .await
                    .unwrap()
                    .unwrap();
                complete = assembler.push_wire_frame(&packet).unwrap();
            }
            assert_eq!(complete, Some(sent));
        }
    }

    #[test]
    fn lost_picture_discards_only_its_chain_until_a_new_keyframe() {
        for multi in [false, true] {
            let state = AppState::default();
            let now = tokio::time::Instant::now();
            let mut s = test_session();
            if multi {
                let mut second = s.info.monitors[0].clone();
                second.id = 1;
                second.is_primary = false;
                s.info.monitors.push(second);
                s.apply_subscription(vec![0, 1]).unwrap();
            } else {
                s.info
                    .capabilities
                    .retain(|c| c != EXT_MULTI_MONITOR_STREAM);
            }
            let monitors: &[u32] = if multi { &[0, 1] } else { &[0] };
            s.info.open_monitor_ids = monitors.to_vec();
            s.window_monitors.insert("window".into(), monitors.to_vec());
            for &mid in monitors {
                assert!(s.queue_received(mid, 1, true, vec![1], now).unwrap());
            }
            state.lock().unwrap().viewers.insert("viewer".into(), s);

            // A payload copy can fail after admission, while the assembler
            // reports the same loss with only validated metadata remaining.
            let dropped = frame(2, if multi { 40_000 } else { 0 }, false);
            if multi {
                assert!(state
                    .lock()
                    .unwrap()
                    .session("viewer")
                    .unwrap()
                    .admit_frame(&dropped, now)
                    .unwrap());
            }
            let mut reported = false;
            discard_failed_video(
                &state,
                "viewer",
                multi,
                ProtocolError::Serialization("video allocation failed".into()),
                Some(dropped),
                || reported = true,
            )
            .unwrap();
            assert!(reported);
            assert!(state.poll("window", "viewer", Some(0)).unwrap().is_empty());
            if multi {
                assert_eq!(state.poll("window", "viewer", Some(1)).unwrap(), [1]);
            }
            let mut inner = state.lock().unwrap();
            let s = inner.session("viewer").unwrap();
            // Legacy stream sequence numbers are not required to be contiguous.
            assert!(!s.admit_frame(&frame(3, 10, false), now).unwrap());
            assert!(s.admit_frame(&frame(4, 10, true), now).unwrap());
            assert!(s.queue_received(0, 4, true, vec![4], now).unwrap());
            assert!(s.admit_frame(&frame(5, 10, false), now).unwrap());
        }
    }

    #[test]
    fn video_pressure_recovery_never_exempts_invalid_frames() {
        let state = AppState::default();
        state
            .lock()
            .unwrap()
            .viewers
            .insert("viewer".into(), test_session());
        let mut invalid = frame(1, 1, true);
        invalid.rects.push(DirtyRect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            data_offset: 0,
            data_len: 2,
        });
        let error = encode_video_payload(&invalid).unwrap_err();
        let expected = error.to_string();
        assert_eq!(
            discard_failed_video(&state, "viewer", true, error, Some(invalid), || {
                panic!("malformed video must not signal pressure")
            })
            .unwrap_err(),
            expected
        );
        let allocation = || ProtocolError::Serialization("video allocation failed".into());
        assert!(
            discard_failed_video(&state, "viewer", true, allocation(), None, || {
                panic!("a partial frame is not a verified loss")
            })
            .is_err()
        );
        let mut resized = frame(1, 0, true);
        resized.width += 1;
        let mut unknown = frame(2, 0, true);
        unknown.monitor_id = 99;
        for wrong in [resized, unknown] {
            let mut reported = false;
            let result =
                discard_failed_video(&state, "viewer", true, allocation(), Some(wrong), || {
                    reported = true
                });
            assert!(result.is_err());
            assert!(reported);
        }
    }

    #[tokio::test]
    async fn truncated_video_and_impossible_reservations_are_errors() {
        let mut wire = declared(100);
        wire.resize(FRAME_HEADER_LEN + 99, 0);
        for multi in [false, true] {
            assert_eq!(read(&wire, multi).await.err().unwrap(), "Truncated frame");
        }
        let reserve = |size| {
            let mut reported = false;
            let result = frame_buffer([0; FRAME_HEADER_LEN], size, || reported = true);
            (result.map(|bytes| bytes.len()), reported)
        };
        assert_eq!(reserve(usize::MAX), (Err("Invalid frame".into()), false));
        // Force try_reserve_exact to fail without actually exhausting memory.
        assert_eq!(
            reserve(usize::MAX - FRAME_HEADER_LEN),
            (Err("Frame allocation failed".into()), true)
        );
        assert_eq!(reserve(3), (Ok(FRAME_HEADER_LEN + 3), false));
    }

    #[test]
    fn viewer_video_rate_counts_rejected_deltas_only_for_live_owned_monitors() {
        let mut s = test_session();
        let mut second = s.info.monitors[0].clone();
        second.id = 1;
        second.is_primary = false;
        s.info.monitors.push(second);
        s.apply_subscription(vec![0, 1]).unwrap();
        let start = Instant::now();
        let end = start + Duration::from_secs(1);
        let rates = |s: &Session, mid| {
            let dto = s.viewer_metrics(Some(mid), end);
            (dto.video_fps_tenths, dto.video_bits_per_second)
        };
        let mut other = frame(1, 500, true);
        other.monitor_id = 1;
        s.info.open_monitor_ids = vec![0, 1];
        for at in [start, end] {
            assert!(s.admit_frame(&other, at.into()).unwrap());
        }
        s.window_monitors.insert("a".into(), vec![0]);
        s.window_monitors.insert("b".into(), vec![1]);
        assert_eq!(rates(&s, 1), (None, None));
        assert!(s.admit_frame(&frame(1, 3000, true), start.into()).unwrap());
        s.queue_received(0, 1, true, vec![0; 4000], start.into())
            .unwrap();
        assert!(s.admit_frame(&other, start.into()).unwrap());
        let half = start + Duration::from_millis(500);
        assert!(!s.admit_frame(&frame(3, 100, false), half.into()).unwrap());
        assert!(!s.admit_frame(&frame(4, 200, false), end.into()).unwrap());
        other.sequence = 2;
        assert!(s.admit_frame(&other, end.into()).unwrap());
        assert_eq!(rates(&s, 0), (Some(20), Some(2400)));
        assert_eq!(rates(&s, 1), (Some(10), Some(4000)));
        assert_eq!(s.viewer_metrics(None, end).video_fps_tenths, None);
        s.window_minimized_at("a", true, end);
        assert!(!s.admit_frame(&frame(5, 100, true), end.into()).unwrap());
        s.window_minimized_at("a", false, end);
        assert!(s.admit_frame(&frame(6, 100, true), end.into()).unwrap());
        assert_eq!(rates(&s, 0), (None, None));
        assert_eq!(rates(&s, 1), (Some(10), Some(4000)));
        s.apply_subscription(vec![1]).unwrap();
        assert_eq!(rates(&s, 1), (None, None));
    }

    #[test]
    fn viewer_video_rate_does_not_cross_desktop_or_link_boundaries() {
        let mut s = test_session();
        s.info.open_monitor_ids = vec![0];
        s.window_monitors.insert("a".into(), vec![0]);
        let start = Instant::now();
        let end = start + Duration::from_secs(1);
        let sample = |s: &mut Session| {
            for at in [start, end] {
                s.admit_frame(&frame(1, 50, true), at.into()).unwrap();
            }
        };
        let fps = |s: &Session| s.viewer_metrics(Some(0), end).video_fps_tenths;
        sample(&mut s);
        assert_eq!(fps(&s), Some(10));
        s.viewer_desktop(DesktopKind::Default, false, false);
        sample(&mut s);
        s.viewer_desktop(DesktopKind::Default, true, false);
        assert_eq!(fps(&s), None);
        s.info.privacy_paused = true;
        sample(&mut s);
        s.info.privacy_paused = false;
        assert_eq!(fps(&s), None);
        sample(&mut s);
        s.display_epoch += 1;
        s.display_acked_epoch = s.display_epoch;
        assert_eq!(fps(&s), None);
        sample(&mut s);
        assert_eq!(fps(&s), Some(10));
        s.reset_viewer_link();
        assert_eq!(fps(&s), None);
        sample(&mut s);
        s.reset_display();
        assert_eq!(fps(&s), None);
    }

    #[test]
    fn deltas_nobody_can_use_are_refused_before_encoding() {
        let mut session = test_session();
        // No window yet: keep the keyframe for it, but not the deltas.
        let now = tokio::time::Instant::now();
        assert!(session.admit_frame(&frame(1, 1, true), now).unwrap());
        assert!(session
            .queue_received(0, 1, true, vec![1], tokio::time::Instant::now())
            .unwrap());
        assert!(!session.admit_frame(&frame(2, 1, false), now).unwrap());
        session.info.open_monitor_ids = vec![0];
        // The dropped delta broke the chain until another keyframe arrives.
        assert!(!session.admit_frame(&frame(3, 1, false), now).unwrap());
        assert!(session.admit_frame(&frame(4, 1, true), now).unwrap());
        assert!(session
            .queue_received(0, 4, true, vec![1], tokio::time::Instant::now())
            .unwrap());
        assert!(session.admit_frame(&frame(5, 1, false), now).unwrap());
        // test_session negotiates multi-monitor, where sequences are continuous.
        assert!(!session.admit_frame(&frame(7, 1, false), now).unwrap());
    }
}

#[cfg(test)]
pub(crate) fn test_peer() -> VerifiedPeer {
    VerifiedPeer {
        peer_id: "node".into(),
        host_name: "pc".into(),
        dns_name: "pc.office".into(),
        tailnet_name: "office".into(),
        tags: Vec::new(),
        tags_verified: true,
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
    fn connect_quality_is_optional_and_matches_viewer_frame_rates() {
        let mut payload = serde_json::json!({
            "peerId": "node", "peerIp": "100.65.2.3",
            "mode": "hostApprovalPopup", "viewOnly": true
        });
        let parse = |value| serde_json::from_value::<ConnectRequestDto>(value);
        assert_eq!(parse(payload.clone()).unwrap().quality, None);
        for (name, profile, fps) in [
            ("auto", QualityProfile::Auto, 60),
            ("sharpText", QualityProfile::SharpText, 30),
            ("balanced", QualityProfile::Balanced, 60),
            ("lowBandwidth", QualityProfile::LowBandwidth, 24),
        ] {
            payload["quality"] = serde_json::json!(name);
            let request = parse(payload.clone()).unwrap();
            let session = info(
                "viewer".into(),
                &test_peer(),
                vec![],
                DesktopKind::Default,
                request.view_only,
                request.quality.unwrap(),
            )
            .unwrap();
            assert_eq!((session.quality, session.target_fps), (profile, fps));
        }
        payload["quality"] = serde_json::json!("unknown");
        assert!(parse(payload).is_err());
    }

    #[test]
    fn picker_and_reveal_require_file_transfer_and_desktop_state() {
        let extra = [
            EXT_HOST_FILE_PICKER.to_owned(),
            EXT_REMOTE_FILE_REVEAL.to_owned(),
            EXT_REMOTE_FILE_HANDOFF.to_owned(),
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
    fn pin_falls_back_to_host_approval() {
        use AuthMode::*;
        for modes in [
            &[HostApprovalPopup][..],
            &[SessionResume, HostApprovalPopup],
            &[HostApprovalPopup, RememberedDevice],
        ] {
            assert_eq!(
                resolve_auth_mode(UnattendedPin, modes),
                Ok((HostApprovalPopup, true)),
                "{modes:?}"
            );
        }
        // An offered mode is used as requested, including the pre-login PIN.
        for (requested, modes) in [
            (UnattendedPin, &[UnattendedPin][..]),
            (UnattendedPin, &[HostApprovalPopup, UnattendedPin]),
            (HostApprovalPopup, &[SessionResume, HostApprovalPopup]),
            (RememberedDevice, &[HostApprovalPopup, RememberedDevice]),
        ] {
            assert_eq!(
                resolve_auth_mode(requested, modes),
                Ok((requested, false)),
                "{requested:?} {modes:?}"
            );
        }
    }

    #[test]
    fn auth_mode_errors_never_blame_the_app_version() {
        use AuthMode::*;
        for (requested, modes, code) in [
            (UnattendedPin, &[][..], "[td:auth.pinUnavailable]"),
            (
                UnattendedPin,
                &[RememberedDevice],
                "[td:auth.pinUnavailable]",
            ),
            (HostApprovalPopup, &[], "[td:auth.modeUnavailable]"),
            (
                HostApprovalPopup,
                &[RememberedDevice],
                "[td:auth.modeUnavailable]",
            ),
            (HostApprovalPopup, &[UnattendedPin], "[td:auth.pinRequired]"),
            (RememberedDevice, &[UnattendedPin], "[td:auth.pinRequired]"),
            (
                RememberedDevice,
                &[HostApprovalPopup],
                crate::device_access::REAUTHENTICATE,
            ),
            (
                RememberedDevice,
                &[HostApprovalPopup, UnattendedPin],
                crate::device_access::REAUTHENTICATE,
            ),
            (RememberedDevice, &[], crate::device_access::REAUTHENTICATE),
            (UnattendedPin, &[SessionResume], "[td:session.reconnecting]"),
            (
                HostApprovalPopup,
                &[SessionResume],
                "[td:session.reconnecting]",
            ),
        ] {
            let error = resolve_auth_mode(requested, modes).unwrap_err();
            assert!(error.starts_with(code), "{requested:?} {modes:?}: {error}");
            assert!(!error.contains("mismatch"), "{error}");
        }
    }

    #[test]
    fn version_and_desktop_mismatches_are_separate() {
        assert!(check_hello(PROTOCOL_VERSION, DesktopKind::Default).is_ok());
        // The launcher maps this text to "check the app version".
        for desktop in [DesktopKind::Default, DesktopKind::Winlogon] {
            assert_eq!(
                check_hello(PROTOCOL_VERSION + 1, desktop).unwrap_err(),
                "Host identity or authentication mode mismatch"
            );
        }
        assert!(check_hello(PROTOCOL_VERSION, DesktopKind::Winlogon)
            .unwrap_err()
            .starts_with("[td:desktop.unavailable]"));
    }

    #[test]
    fn lock_screen_errors_are_actionable_and_redacted() {
        for mode in [AuthMode::HostApprovalPopup, AuthMode::RememberedDevice] {
            assert!(resolve_auth_mode(mode, &[AuthMode::UnattendedPin])
                .unwrap_err()
                .starts_with("[td:auth.pinRequired]"));
        }
        let error = handshake_response(WireMessage::Error {
            code: ErrorCode::DesktopAccessDenied,
            message: "private".into(),
        })
        .unwrap_err();
        assert!(error.starts_with("[td:desktop.unavailable]") && !error.contains("private"));
        assert_eq!(
            handshake_response(WireMessage::Error {
                code: ErrorCode::PeerRejected,
                message: "Host already connected".into(),
            })
            .unwrap_err(),
            "Host already connected"
        );
        use ErrorCode::{DesktopAccessDenied, Internal, PeerRejected, Unauthorized};
        for (code, message, expected) in [
            (PeerRejected, "Host disabled", "[td:host.disabled]"),
            (
                PeerRejected,
                "No authentication mode available",
                "[td:auth.noModes]",
            ),
            (
                DesktopAccessDenied,
                "Screen capture unavailable",
                "[td:desktop.captureUnavailable]",
            ),
            (
                Internal,
                "Sign-in data unavailable",
                "[td:auth.dataUnavailable]",
            ),
            // The message alone decides nothing.
            (Unauthorized, "Host disabled", "Connection declined"),
        ] {
            let message = message.to_owned();
            let error = handshake_response(WireMessage::Error { code, message }).unwrap_err();
            assert!(error.starts_with(expected), "{error}");
            assert!(!transient(&error));
        }
        for code in [ErrorCode::PeerRejected, ErrorCode::Unauthorized] {
            let message = "Connection declined".to_owned();
            assert_eq!(
                handshake_response(WireMessage::Error { code, message }).unwrap_err(),
                "Connection declined"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn exhausted_cli_checks_allow_resume_but_expired_keys_do_not() {
        let peer = test_peer();
        let start = tokio::time::Instant::now();
        let error = verify_with_retry(
            &peer,
            || {
                std::future::ready(Err(verification_error(
                    &peer,
                    TailnetError::TailscaleUnavailable("timeout".into()),
                )))
            },
            || std::future::ready(Ok(())),
        )
        .await
        .unwrap_err();
        assert_eq!(error, "Peer verification unavailable");
        assert!(transient(&error));
        let mut expired = peer.clone();
        expired.ttl_secs = 0;
        for result in [
            Ok(expired),
            Err(verification_error(
                &peer,
                TailnetError::PeerNotVerified("expired".into()),
            )),
            Err(verification_error(&peer, TailnetError::VerificationExpired)),
        ] {
            let error = verify_with_retry(
                &peer,
                || std::future::ready(result.clone()),
                || std::future::ready(Ok(())),
            )
            .await
            .unwrap_err();
            assert_eq!(error, "Peer identity changed");
            assert!(!transient(&error));
        }
        assert_eq!(start.elapsed(), Duration::from_secs(8));
    }

    #[tokio::test(start_paused = true)]
    async fn slow_cli_keeps_a_session_only_within_its_last_verification() {
        use std::future::ready;
        let mut peer = test_peer();
        peer.verified_at_unix = now_unix().unwrap();
        peer.ttl_secs = 300;
        let slow = || ready(Err(VERIFICATION_SLOW.to_owned()));
        // A timeout may carry over the unrenewed identity only.
        assert_eq!(
            verify_with_retry(&peer, slow, || std::future::ready(Ok(())))
                .await
                .unwrap(),
            None
        );
        let mut stale = peer.clone();
        stale.verified_at_unix -= 300;
        let error = verify_with_retry(&stale, slow, || std::future::ready(Ok(())))
            .await
            .unwrap_err();
        assert_eq!(error, "Peer verification unavailable");
        assert!(transient(&error));

        // Timeouts never hide a real answer that follows them.
        for last in ["Peer verification unavailable", "Peer identity changed"] {
            let mut calls = 0;
            let error = verify_with_retry(
                &peer,
                || {
                    calls += 1;
                    ready(Err(if calls == 4 { last } else { VERIFICATION_SLOW }.into()))
                },
                || std::future::ready(Ok(())),
            )
            .await
            .unwrap_err();
            assert_eq!(error, last);
        }
    }

    #[test]
    fn local_recovery_keeps_viewer_failures_separate_from_host_denials() {
        for failure in [
            "Connection closed",
            "Truncated frame",
            "Send failed",
            "Send timeout",
            "Heartbeat lost",
            "Peer verification unavailable",
            "Frame timeout",
            "Frame send failed",
            "Host restarting",
            "Monitor subscription timed out",
        ] {
            assert!(transient(failure), "{failure}");
        }
        for terminal in [
            "Connection declined",
            "approvalTimedOut",
            "Control withdrawn",
            "Peer expired",
            "Peer verification unavailable: identity changed",
            "",
        ] {
            assert!(!transient(terminal), "{terminal}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn offline_peer_is_retryable_only_for_the_original_binding() {
        let peer = test_peer();
        for change in 0..4 {
            let mut offline = peer.clone();
            match change {
                1 => offline.peer_id.push('x'),
                2 => offline.tailnet_name.push('x'),
                3 => offline.tailscale_ip = "100.64.7.18".parse().unwrap(),
                _ => {}
            }
            let error = verification_error(
                &peer,
                TailnetError::PeerOffline {
                    peer_id: offline.peer_id,
                    tailnet_name: offline.tailnet_name,
                    ip: offline.tailscale_ip,
                },
            );
            let start = tokio::time::Instant::now();
            let result = verify_with_retry(
                &peer,
                || std::future::ready(Err(error.clone())),
                || std::future::ready(Ok(())),
            )
            .await;
            assert_eq!(transient(&result.unwrap_err()), change == 0);
            assert!(start.elapsed().is_zero());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn transient_peer_checks_retry_but_identity_mismatch_is_immediate() {
        let peer = test_peer();
        let mut attempts = 0;
        let start = tokio::time::Instant::now();
        let refreshed = verify_with_retry(
            &peer,
            || {
                attempts += 1;
                std::future::ready(if attempts == 4 {
                    Ok(peer.clone())
                } else {
                    Err(verification_error(
                        &peer,
                        TailnetError::TailscaleUnavailable("timeout".into()),
                    ))
                })
            },
            || std::future::ready(Ok(())),
        )
        .await
        .unwrap();
        assert_eq!(refreshed.as_ref(), Some(&peer));
        assert_eq!(start.elapsed(), Duration::from_secs(8));
        for i in 0..4 {
            let mut other = peer.clone();
            match i {
                0 => other.peer_id.push('x'),
                1 => other.tailnet_name.push('x'),
                2 => other.dns_name = "pc.other.ts.net".into(),
                _ => other.tailscale_ip = "100.65.2.4".parse().unwrap(),
            }
            assert!(verify_with_retry(
                &peer,
                || std::future::ready(Ok(other.clone())),
                || std::future::ready(Ok(())),
            )
            .await
            .is_err());
        }
        assert_eq!(start.elapsed(), Duration::from_secs(8));
    }

    #[test]
    fn peer_tag_refresh_does_not_wait_past_expiry() {
        let mut peer = test_peer();
        peer.verified_at_unix = 100;
        peer.ttl_secs = 60;
        assert_eq!(verification_delay(&peer, 100), Duration::from_secs(45));
        assert_eq!(verification_delay(&peer, 154), Duration::from_secs(6));
        assert_eq!(verification_delay(&peer, 160), Duration::ZERO);
        assert_eq!(verification_delay(&peer, 161), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn expired_verification_still_gets_one_lookup_but_no_unavailable_or_parse_retry() {
        let fresh = test_peer();
        let mut expired = fresh.clone();
        expired.ttl_secs = 0;
        let start = tokio::time::Instant::now();
        for failure in [
            TailnetError::TailscaleUnavailable("unavailable".into()),
            TailnetError::Parse("bad status".into()),
        ] {
            let error = verification_error(&expired, failure);
            let mut attempts = 0;
            let result = verify_with_retry(
                &expired,
                || {
                    attempts += 1;
                    std::future::ready(Err(error.clone()))
                },
                || std::future::ready(Ok(())),
            )
            .await;
            assert_eq!(attempts, 1);
            assert!(transient(&result.unwrap_err()));
            assert!(start.elapsed().is_zero());
        }
        let renewed = verify_with_retry(
            &expired,
            || std::future::ready(Ok(fresh.clone())),
            || std::future::ready(Ok(())),
        )
        .await
        .unwrap();
        assert_eq!(renewed, Some(fresh));
    }

    #[tokio::test(start_paused = true)]
    async fn verification_grace_bounds_backoff_and_in_flight_retries_by_original_expiry() {
        for stalled in [false, true] {
            let mut peer = test_peer();
            // Expire between the second retry (3 s) and the third (8 s).
            peer.ttl_secs = 6;
            let start = tokio::time::Instant::now();
            let mut attempts = 0;
            let result = verify_with_retry(
                &peer,
                || {
                    attempts += 1;
                    let stall = stalled && attempts > 1;
                    async move {
                        if stall {
                            tokio::time::sleep(Duration::from_secs(10)).await;
                        }
                        Err("Peer verification unavailable".into())
                    }
                },
                || std::future::ready(Ok(())),
            )
            .await;
            assert!(transient(&result.unwrap_err()));
            assert_eq!(attempts, if stalled { 2 } else { 3 });
            assert!(start.elapsed() <= Duration::from_secs(peer.ttl_secs));
        }
    }

    #[tokio::test]
    async fn peer_tag_policy_live_recheck_applies_inbound_rules_only_to_the_host() {
        use tailnet_desk_service::HostStore;
        let dir =
            std::env::temp_dir().join(format!("td-live-peer-{:032x}", rand::random::<u128>()));
        let store = HostStore::for_dir(dir.clone(), false);
        let mut peer = test_peer();
        peer.tags.push("tag:guest".into());
        let policy = PeerTagPolicy {
            network: peer.tailnet_name.clone(),
            dns_suffix: peer.tag_dns_suffix().into(),
            blocked_tags: peer.tags.clone(),
            inactive_tags: peer.tags.clone(),
            ..Default::default()
        };
        store.change_peer_tag_policy(&policy).unwrap();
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
        let state = AppState::default();
        let mut session = test_session();
        let id = session.info.session_id.clone();
        session.info.is_host = true;
        session.peer = Some(peer.clone());
        session.host_auth_mode = Some(AuthMode::UnattendedPin);
        state.lock().unwrap().incoming = Some(session);
        let link = PeerLink::capture(&state, &id).unwrap();
        let check = || check_live_inbound(&link, || Ok(store.clone()));
        rule(PeerInboundPolicy::Trusted);
        check().await.unwrap();
        store
            .set_peer_view_only(
                &peer.tailnet_name,
                &peer.peer_id,
                &peer.host_name,
                &ip,
                true,
            )
            .unwrap();
        assert!(check().await.is_err());
        state.lock().unwrap().session(&id).unwrap().info.view_only = true;
        check().await.unwrap();
        rule(PeerInboundPolicy::AlwaysApprove);
        assert!(check().await.is_err());
        state.lock().unwrap().session(&id).unwrap().host_auth_mode =
            Some(AuthMode::HostApprovalPopup);
        check().await.unwrap();
        // Even an unrestricted verification delay cannot keep a blocked peer.
        rule(PeerInboundPolicy::Blocked);
        allow_verification_grace(&link, &peer, async { Ok(policy) })
            .await
            .unwrap();
        let denied = check().await.unwrap_err();
        assert!(!transient(&denied));

        let viewer_state = AppState::default();
        let mut viewer = test_session();
        viewer.peer = Some(peer);
        viewer_state
            .lock()
            .unwrap()
            .viewers
            .insert(id.clone(), viewer);
        let viewer_link = PeerLink::capture(&viewer_state, &id).unwrap();
        check_live_inbound(&viewer_link, || panic!("outbound link read inbound rules"))
            .await
            .unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn peer_tag_lookup_failure_invalidates_evidence_before_any_retry_or_resume() {
        let mut peer = test_peer();
        peer.tags = vec!["tag:ops".into()];
        let restricted = PeerTagPolicy {
            network: peer.tailnet_name.clone(),
            dns_suffix: peer.tag_dns_suffix().into(),
            tags: peer.tags.clone(),
            ..Default::default()
        };
        for failure in [
            "Connection closed",
            VERIFICATION_SLOW,
            "Peer verification unavailable",
        ] {
            for policy in [Ok(restricted.clone()), Err("No policy".to_owned())] {
                let state = AppState::default();
                let mut session = test_session();
                session.peer = Some(peer.clone());
                let id = session.info.session_id.clone();
                state.lock().unwrap().viewers.insert(id.clone(), session);
                let link = PeerLink::capture(&state, &id).unwrap();
                let start = tokio::time::Instant::now();
                let mut attempts = 0;
                let denied = verify_with_retry(
                    &peer,
                    || {
                        attempts += 1;
                        std::future::ready(Err(failure.into()))
                    },
                    || {
                        allow_verification_grace(&link, &peer, async {
                            let inner = state.lock().unwrap();
                            let current = inner.viewer(&id).unwrap().peer.as_ref().unwrap();
                            assert!(current.tags.is_empty());
                            policy.clone()
                        })
                    },
                )
                .await
                .unwrap_err();
                let expected = if policy.is_ok() {
                    crate::device_access::TAG_NOT_ALLOWED
                } else {
                    crate::device_access::TAG_POLICY_UNAVAILABLE
                };
                assert_eq!(denied, expected);
                assert!(!transient(&denied));
                assert_eq!(attempts, 1);
                assert!(start.elapsed().is_zero());
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn unrestricted_timeout_cannot_keep_tags_for_a_later_policy_change() {
        let state = AppState::default();
        let mut peer = test_peer();
        peer.tags = vec!["tag:ops".into()];
        let mut session = test_session();
        let id = session.info.session_id.clone();
        session.peer = Some(peer.clone());
        state.lock().unwrap().viewers.insert(id.clone(), session);
        let link = PeerLink::capture(&state, &id).unwrap();
        let result = verify_with_retry(
            &peer,
            || std::future::ready(Err(VERIFICATION_SLOW.into())),
            || allow_verification_grace(&link, &peer, async { Ok(PeerTagPolicy::default()) }),
        )
        .await
        .unwrap();
        assert!(result.is_none());
        state
            .enforce_peer_tag_policy(&PeerTagPolicy {
                network: peer.tailnet_name.clone(),
                dns_suffix: peer.tag_dns_suffix().into(),
                tags: peer.tags,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            state.lock().unwrap().viewer(&id).unwrap().info.state,
            "disconnected"
        );
    }

    #[test]
    fn peer_tag_denial_precedes_typed_and_remembered_credential_prompts() {
        let mut peer = test_peer();
        peer.dns_name = "pc.office.ts.net".into();
        let policy = PeerTagPolicy {
            network: peer.tailnet_name.clone(),
            dns_suffix: peer.tag_dns_suffix().into(),
            tags: vec!["tag:ops".into()],
            ..Default::default()
        };
        let mut request: ConnectRequestDto = serde_json::from_value(serde_json::json!({
            "peerId": peer.peer_id, "peerIp": peer.tailscale_ip,
            "mode": "hostApprovalPopup", "viewOnly": true
        }))
        .unwrap();
        for mode in [
            AuthMode::HostApprovalPopup,
            AuthMode::RememberedDevice,
            AuthMode::UnattendedPin,
            AuthMode::TotpOnly,
            AuthMode::OneTimeCode,
        ] {
            request.mode = mode;
            request.pin = Some(Zeroizing::new("123456".into()));
            request.otp_code = Some(Zeroizing::new("invalid".into()));
            let error = viewer_credentials(&mut request, &policy, &peer)
                .err()
                .unwrap();
            assert_eq!(error, crate::device_access::TAG_NOT_ALLOWED);
            assert!(!transient(&error));
            assert!(request.pin.is_some() && request.otp_code.is_some());
        }
        peer.tags = policy.tags.clone();
        request.mode = AuthMode::UnattendedPin;
        let error = viewer_credentials(&mut request, &policy, &peer)
            .err()
            .unwrap();
        assert_eq!(error, "Invalid OTP");
    }

    #[test]
    fn refreshed_session_tags_replace_old_evidence_only_on_the_bound_peer() {
        let state = AppState::default();
        let mut session = test_session();
        let id = session.info.session_id.clone();
        let mut peer = test_peer();
        peer.dns_name = "pc.office.ts.net".into();
        session.peer = Some(VerifiedPeer {
            tags: vec!["tag:old".into()],
            verified_at_unix: peer.verified_at_unix - 1,
            ..peer.clone()
        });
        state.lock().unwrap().viewers.insert(id.clone(), session);
        peer.tags = vec!["tag:current".into()];
        let link = PeerLink::capture(&state, &id).unwrap();
        assert!(bind_session_peer(&link, &mut peer).unwrap().is_none());
        let mut older = peer.clone();
        older.verified_at_unix -= 1;
        older.tags = vec!["tag:old".into()];
        let superseded = bind_session_peer(&link, &mut older).unwrap().unwrap();
        assert_eq!(older, peer);
        let mut other = peer.clone();
        other.peer_id.push('x');
        other.tags.clear();
        assert!(bind_session_peer(&link, &mut other).is_err());
        let policy = |tag: &str| PeerTagPolicy {
            network: peer.tailnet_name.clone(),
            dns_suffix: peer.tag_dns_suffix().into(),
            tags: vec![tag.into()],
            ..Default::default()
        };
        let now = now_unix().unwrap();
        for tag in ["tag:old", "tag:current"] {
            assert_eq!(
                check_superseded_lookup(&policy(tag), &superseded, &older, now).unwrap_err(),
                crate::device_access::TAG_NOT_ALLOWED
            );
        }
        let mut either = policy("tag:current");
        either.tags.push("tag:old".into());
        check_superseded_lookup(&either, &superseded, &older, now).unwrap();
        state
            .enforce_peer_tag_policy(&policy("tag:current"))
            .unwrap();
        {
            let inner = state.lock().unwrap();
            let viewer = inner.viewer(&id).unwrap();
            assert_eq!(viewer.peer.as_ref(), Some(&peer));
            assert_eq!(viewer.info.state, "connected");
        }
        state.enforce_peer_tag_policy(&policy("tag:old")).unwrap();
        assert_eq!(
            state.lock().unwrap().viewer(&id).unwrap().info.state,
            "disconnected"
        );
        assert!(bind_session_peer(&link, &mut peer).is_err());
    }

    #[test]
    fn peer_tag_same_second_callbacks_cannot_restore_withdrawn_membership() {
        let state = AppState::default();
        let mut session = test_session();
        let id = session.info.session_id.clone();
        let mut old = test_peer();
        old.tags = vec!["tag:ops".into(), "tag:shared".into()];
        session.peer = Some(old.clone());
        state.lock().unwrap().viewers.insert(id.clone(), session);
        let link = PeerLink::capture(&state, &id).unwrap();
        let mut update = VerifiedPeer {
            tags: vec!["tag:other".into(), "tag:shared".into()],
            ..old.clone()
        };
        assert!(bind_session_peer(&link, &mut update).unwrap().is_none());
        let block_only = PeerTagPolicy {
            network: old.tailnet_name.clone(),
            dns_suffix: old.tag_dns_suffix().into(),
            blocked_tags: vec!["tag:other".into()],
            ..Default::default()
        };
        assert!(
            crate::device_access::check_peer_tags(&block_only, &update, now_unix().unwrap())
                .is_err()
        );
        let mut delayed = old.clone();
        assert!(bind_session_peer(&link, &mut delayed).unwrap().is_none());
        assert!(!delayed.tags_verified);
        for lag in [0, 1] {
            let mut retry = old.clone();
            retry.verified_at_unix -= lag;
            let superseded = bind_session_peer(&link, &mut retry).unwrap();
            assert_eq!(superseded.is_some(), lag != 0);
            assert_eq!(retry, update);
        }
        assert_eq!(
            state.lock().unwrap().viewer(&id).unwrap().peer.as_ref(),
            Some(&update)
        );
    }

    #[tokio::test]
    async fn peer_tag_late_success_after_failure_cannot_renew_membership() {
        let state = AppState::default();
        let mut session = test_session();
        let id = session.info.session_id.clone();
        let mut prior = test_peer();
        prior.dns_name = "pc.office.ts.net".into();
        prior.verified_at_unix -= 2;
        prior.tags = vec!["tag:ops".into()];
        session.peer = Some(prior.clone());
        state.lock().unwrap().viewers.insert(id.clone(), session);

        let link = PeerLink::capture(&state, &id).unwrap();
        let mut unrelated = prior.clone();
        unrelated.peer_id.push('x');
        assert!(allow_verification_grace(&link, &unrelated, async {
            panic!("wrong identity must fail before a policy lookup")
        })
        .await
        .is_err());
        assert_eq!(
            state.lock().unwrap().viewer(&id).unwrap().peer.as_ref(),
            Some(&prior)
        );
        allow_verification_grace(&link, &prior, async { Ok(PeerTagPolicy::default()) })
            .await
            .unwrap();
        let mut invalidated = prior.clone();
        invalidated.invalidate_tags();
        assert_eq!(
            state.lock().unwrap().viewer(&id).unwrap().peer.as_ref(),
            Some(&invalidated)
        );
        // This reply is newer than the last successful proof, but older than
        // the failure. Comparing only verified_at_unix would restore its tags.
        let mut delayed = prior.clone();
        delayed.verified_at_unix += 1;
        assert!(bind_session_peer(&link, &mut delayed).unwrap().is_none());
        assert!(delayed.tags.is_empty());
        state
            .enforce_peer_tag_policy(&PeerTagPolicy {
                network: prior.tailnet_name.clone(),
                dns_suffix: prior.tag_dns_suffix().into(),
                tags: prior.tags,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            state.lock().unwrap().viewer(&id).unwrap().info.state,
            "disconnected"
        );
    }

    #[test]
    fn peer_tag_failed_consent_or_resume_lookup_cannot_revoke_a_replacement_link() {
        let state = AppState::default();
        let mut session = test_session();
        let id = session.info.session_id.clone();
        let mut peer = test_peer();
        peer.tags = vec!["tag:ops".into()];
        session.peer = Some(peer.clone());
        let (old_tx, _old_rx) = mpsc::channel(1);
        session.sender = Some(old_tx.clone());
        state.lock().unwrap().viewers.insert(id.clone(), session);
        let live = PeerLink::capture(&state, &id).unwrap();
        state
            .lock()
            .unwrap()
            .session(&id)
            .unwrap()
            .suspend_viewer(1);
        let recovery = PeerLink::capture(&state, &id).unwrap();
        let (new_tx, _new_rx) = mpsc::channel(1);
        {
            let mut inner = state.lock().unwrap();
            let session = inner.session(&id).unwrap();
            session.sender = Some(new_tx);
            session.info.state = "connected".into();
            session.info.reconnect_attempt = 0;
        }
        for stale in [&live, &recovery] {
            let proof = ViewerProof::Existing(stale);
            let failed = proof.lookup::<()>(&peer, Err("Peer verification unavailable".into()));
            assert_eq!(failed.unwrap_err(), "Session ended");
            let mut denied = peer.clone();
            denied.tags.clear();
            assert!(proof.bind(&mut denied).is_err());
        }
        // Keep the old sender alive through the checks: a different channel,
        // not merely a failed WeakSender upgrade, must prevent publication.
        drop(old_tx);
        assert_eq!(
            state.lock().unwrap().viewer(&id).unwrap().peer.as_ref(),
            Some(&peer)
        );
        let current = PeerLink::capture(&state, &id).unwrap();
        let failed = ViewerProof::Existing(&current)
            .lookup::<()>(&peer, Err("Peer verification unavailable".into()));
        assert_eq!(failed.unwrap_err(), "Peer verification unavailable");
        assert!(state
            .lock()
            .unwrap()
            .viewer(&id)
            .unwrap()
            .peer
            .as_ref()
            .unwrap()
            .tags
            .is_empty());
    }

    #[test]
    fn peer_tag_optional_probe_never_extends_identity_or_masks_a_different_peer() {
        let mut peer = test_peer();
        let unavailable = || Err("Peer verification unavailable".to_owned());
        assert!(optional_tag_proof(&peer, unavailable()).unwrap().is_none());
        assert!(optional_tag_proof(&peer, Err("Peer identity changed".into())).is_err());
        peer.ttl_secs = 0;
        assert!(optional_tag_proof(&peer, unavailable()).is_err());
    }

    #[test]
    fn peer_tag_activation_publishes_only_membership_verified_after_approval() {
        let state = AppState::default();
        let mut tls = test_peer();
        tls.dns_name = "pc.office.ts.net".into();
        tls.tags = vec!["tag:old".into()];
        let now = tls.verified_at_unix;
        let unrestricted = PeerTagPolicy::default();
        let activation = ViewerRefresh::from_tls(&tls);
        let pending = state.reserve_viewer(&tls.peer_id).unwrap();
        let proof = ViewerProof::Opening(&pending);
        pending.bind_verified_peer(&tls).unwrap();

        // An unrestricted HelloAck cannot keep the pre-approval tags.
        assert!(!ViewerRefresh::Interim.needs_lookup(&tls, &unrestricted, now));
        assert!(bind_cached_identity(&mut tls, proof).unwrap().is_none());
        assert!(tls.tags.is_empty());
        assert!(activation.needs_lookup(&tls, &unrestricted, now));
        let untagged = ViewerRefresh::from_tls(&tls);
        assert!(!untagged.needs_lookup(&tls, &unrestricted, now));
        assert!(untagged.needs_lookup(&tls, &unrestricted, now + tls.ttl_secs));

        let mut fresh = tls.clone();
        fresh.tags = vec!["tag:ops".into()];
        fresh.tags_verified = true;
        assert!(proof.bind(&mut fresh).unwrap().is_none());
        let mut policy = PeerTagPolicy {
            network: fresh.tailnet_name.clone(),
            dns_suffix: fresh.tag_dns_suffix().into(),
            tags: fresh.tags.clone(),
            ..Default::default()
        };
        assert!(untagged.needs_lookup(&tls, &policy, now));
        let mut session = test_session();
        let id = pending.id.clone();
        session.info.session_id.clone_from(&id);
        session.sender = Some(mpsc::channel(1).0);
        session.peer = Some(fresh);
        pending.activate(session).unwrap();
        state.enforce_peer_tag_policy(&policy).unwrap();
        assert_eq!(
            state.lock().unwrap().viewer(&id).unwrap().info.state,
            "connected"
        );
        policy.tags = vec!["tag:old".into()];
        state.enforce_peer_tag_policy(&policy).unwrap();
        assert_eq!(
            state.lock().unwrap().viewer(&id).unwrap().info.state,
            "disconnected"
        );
    }

    #[test]
    fn peer_tag_activation_keeps_resume_history_and_rechecks_current_membership() {
        let state = AppState::default();
        let mut session = test_session();
        let id = session.info.session_id.clone();
        session.suspend_viewer(1);
        let mut tls = test_peer();
        tls.dns_name = "pc.office.ts.net".into();
        tls.tags = vec!["tag:ops".into()];
        let now = tls.verified_at_unix;
        tls.verified_at_unix -= 1;
        session.peer = Some(tls.clone());
        state.lock().unwrap().viewers.insert(id.clone(), session);
        let link = PeerLink::capture(&state, &id).unwrap();
        let proof = ViewerProof::Existing(&link);
        let mut prior = tls.clone();
        assert!(bind_cached_identity(&mut prior, proof).unwrap().is_none());

        // A same-second withdrawal still wins. The TLS hint can trigger a
        // post-restore lookup, but cannot itself put the old tags back.
        let activation = ViewerRefresh::from_tls(&tls);
        let mut current = tls.clone();
        assert!(proof.bind(&mut current).unwrap().is_none());
        assert!(current.tags.is_empty());
        assert!(activation.needs_lookup(&current, &PeerTagPolicy::default(), now));
        tls.verified_at_unix = now;
        assert!(proof.bind(&mut tls).unwrap().is_none());
        let policy = PeerTagPolicy {
            network: tls.tailnet_name.clone(),
            dns_suffix: tls.tag_dns_suffix().into(),
            tags: tls.tags.clone(),
            ..Default::default()
        };
        state.enforce_peer_tag_policy(&policy).unwrap();
        let inner = state.lock().unwrap();
        let viewer = inner.viewer(&id).unwrap();
        assert_eq!(viewer.peer.as_ref(), Some(&tls));
        assert_eq!(viewer.info.state, "reconnecting");
    }

    #[test]
    fn peer_tag_cached_identity_cannot_authorize_a_new_or_resuming_viewer() {
        let state = AppState::default();
        let mut tls = test_peer();
        tls.dns_name = "pc.office.ts.net".into();
        tls.tags = vec!["tag:ops".into()];
        let policy = PeerTagPolicy {
            network: tls.tailnet_name.clone(),
            dns_suffix: tls.tag_dns_suffix().into(),
            tags: tls.tags.clone(),
            blocked_tags: vec!["tag:guest".into()],
            inactive_tags: tls.tags.clone(),
            ..Default::default()
        };
        let mut pending = state.reserve_viewer(&tls.peer_id).unwrap();
        pending.bind_verified_peer(&tls).unwrap();
        let mut cached = tls.clone();
        assert!(
            bind_cached_identity(&mut cached, ViewerProof::Opening(&pending))
                .unwrap()
                .is_none()
        );
        assert!(
            crate::device_access::check_peer_tags(&policy, &cached, now_unix().unwrap()).is_err()
        );
        state.enforce_peer_tag_policy(&policy).unwrap();
        pending.cancelled.as_mut().unwrap().try_recv().unwrap();

        let mut session = test_session();
        let id = session.info.session_id.clone();
        session.info.state = "reconnecting".into();
        session.peer = Some(tls.clone());
        state.lock().unwrap().viewers.insert(id.clone(), session);
        let link = PeerLink::capture(&state, &id).unwrap();
        assert!(bind_cached_identity(&mut tls, ViewerProof::Existing(&link))
            .unwrap()
            .is_none());
        assert!(tls.tags.is_empty());
        state.enforce_peer_tag_policy(&policy).unwrap();
        assert_eq!(
            state.lock().unwrap().viewer(&id).unwrap().info.state,
            "disconnected"
        );
    }

    #[test]
    fn outbound_locked_peer_is_rejected_with_typed_error_code() {
        let state = AppState::default();
        assert!(check_outbound_unlocked(&state, "peer-1").is_ok());
        state
            .lock()
            .unwrap()
            .prefs
            .set_peer_locked("peer-1".into(), true);
        let err = check_outbound_unlocked(&state, " peer-1 ").unwrap_err();
        assert!(err.starts_with("[td:peer.outboundLocked]"));
        assert!(check_outbound_unlocked(&state, "peer-2").is_ok());
        state
            .lock()
            .unwrap()
            .prefs
            .set_peer_locked("peer-1".into(), false);
        assert!(check_outbound_unlocked(&state, "peer-1").is_ok());
    }
}

#[test]
fn stale_applied_syncs_only_valid_expected_replies() {
    let mut s = test_session();
    s.info.monitors.push(MonitorInfo {
        id: 1,
        is_primary: false,
        ..s.info.monitors[0].clone()
    });
    let mut tagged = tagged_assembler(false);
    for _ in 0..2 {
        s.begin_change(&[1], oneshot::channel().0);
        s.reset_display();
    }
    let mut apply = |s: &mut Session, ids: &[u32]| {
        active_monitors(s, &mut tagged, ids, MonitorChangeCause::Applied, None)
    };
    assert!(apply(&mut s, &[77]).is_err());
    assert_eq!(s.stale_monitor_replies, 2);
    assert_eq!(s.subscribed, [0]);
    assert_eq!(apply(&mut s, &[1]).unwrap(), Some(vec![0]));
    assert_eq!(s.subscribed, [1]);
    assert_eq!(s.info.active_monitor_id, 1);
    assert_eq!(s.stale_monitor_replies, 1);
    assert!(s.change.is_none());
    assert_eq!(apply(&mut s, &[1]).unwrap(), None);
    assert_eq!(s.stale_monitor_replies, 0);
    assert_eq!(
        apply(&mut s, &[0]).unwrap_err(),
        "Unexpected monitor response"
    );
    assert_eq!(s.subscribed, [1]);
}

#[test]
fn edge_snap_requires_both_viewer_and_inapp_host_offers() {
    let base = extensions();
    let viewer = viewer_extra_extensions(true, true);
    let host = negotiate_inapp_host(&base, &viewer);
    let (ack_base, mut ack_extra) = split_extensions(&host);
    assert_eq!(ack_base, base);
    assert!(ack_extra.iter().any(|e| e == EXT_SUPPRESS_EDGE_SNAP));
    assert_eq!(negotiate_viewer(&ack_base, &ack_extra, true, true), host);

    ack_extra.retain(|e| e != EXT_SUPPRESS_EDGE_SNAP);
    let legacy = negotiate_viewer(&base, &ack_extra, true, true);
    assert_eq!(negotiate_inapp_host(&base, &ack_extra), legacy);
    assert_eq!(split_extensions(&legacy), (base, ack_extra));
}

#[test]
fn cursor_state_requires_both_peers_and_an_extra_slot() {
    let base = extensions();
    assert_eq!(base.len(), 8);
    assert!(!base.iter().any(|e| e == EXT_HOST_CURSOR_STATE));
    for extra in [
        viewer_extra_extensions(true, true),
        inapp_host_extra_extensions(),
    ] {
        assert!(extra.len() <= 16 && extra.iter().any(|e| e == EXT_HOST_CURSOR_STATE));
        assert!(negotiate_viewer(&base, &extra, true, true)
            .iter()
            .any(|e| e == EXT_HOST_CURSOR_STATE));
        let legacy: Vec<_> = extra
            .into_iter()
            .filter(|e| e != EXT_HOST_CURSOR_STATE)
            .collect();
        assert!(!negotiate_viewer(&base, &legacy, true, true)
            .iter()
            .any(|e| e == EXT_HOST_CURSOR_STATE));
    }
}

#[test]
fn cursor_events_require_negotiation_and_a_visible_owner() {
    let mut s = test_session();
    s.window_monitors.insert("left".into(), vec![0, 7]);
    s.window_monitors.insert("right".into(), vec![1]);
    let route = |s: &mut Session, negotiated, paused, mid| {
        display::cursor_event(
            s,
            negotiated,
            paused,
            mid,
            false,
            Some(RemoteCursorShape::EwResize),
        )
    };
    assert_eq!(route(&mut s, false, false, 0).unwrap_err(), "Session ended");
    let (target, payload) = route(&mut s, true, false, 0).unwrap().unwrap();
    assert_eq!(target, "left");
    assert_eq!(
        payload,
        serde_json::json!({"sessionId":"viewer","monitorId":0,"bakedInVideo":false,"shape":"ewResize"})
    );
    let (_, legacy) = display::cursor_event(&mut s, true, false, 0, true, None)
        .unwrap()
        .unwrap();
    assert_eq!(
        legacy,
        serde_json::json!({"sessionId":"viewer","monitorId":0,"bakedInVideo":true,"shape":null})
    );
    assert!(route(&mut s, true, false, 7).unwrap().is_none());
    assert!(route(&mut s, true, true, 0).unwrap().is_none());
    s.desktop_held.set(true);
    assert!(route(&mut s, true, false, 0).unwrap().is_none());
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

#[test]
fn split_extensions_uses_static_extra_table_and_never_overflows_base_slots() {
    let mut selected = extensions();
    // The in-app offer leaves four slots for dynamic and unknown extensions.
    selected.extend(inapp_host_extra_extensions());
    selected.extend(
        [
            "videoHevc",
            "audioOpus",
            "quicTransport",
            "futureUnknownExt",
        ]
        .into_iter()
        .map(String::from),
    );
    let (base, extra) = split_extensions(&selected);
    assert_eq!(base, extensions());
    assert_eq!(base.len(), 8);
    assert!(extra.iter().any(|e| e == "videoHevc"));
    assert!(extra.iter().any(|e| e == "audioOpus"));
    assert!(extra.iter().any(|e| e == "quicTransport"));
    assert!(extra.iter().any(|e| e == "futureUnknownExt"));
    assert!(extra.len() <= 16);

    // Wire round-trip must succeed with base 8/8 and dynamic/unadvertised extra items in extra_extensions.
    let wire = encode_wire_message(&WireMessage::Hello {
        protocol_version: PROTOCOL_VERSION,
        client_name: "TailnetDesk".into(),
        peer_id: String::new(),
        capabilities: vec![Capability::DirtyRectBgra],
        extensions: base.clone(),
        extra_extensions: extra.clone(),
    })
    .unwrap();
    let (decoded, _) = decode_pre_auth_wire_message(&wire).unwrap();
    assert!(matches!(
        decoded,
        WireMessage::Hello {
            extensions: ref b,
            extra_extensions: ref e,
            ..
        } if b == &base && e == &extra
    ));
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn viewer_write_first_image_waits_for_layout_ack_but_not_later_controls() {
    check_first_image_order(false).await;
    check_first_image_order(true).await;
}

#[cfg(test)]
async fn check_first_image_order(image_first: bool) {
    // A one-byte pipe lets us enqueue both messages during the last mouse move,
    // before the writer takes its fairness shortcut. No timers or real clipboard.
    let (mut socket, mut reader) = tokio::io::duplex(1);
    let (controls, rx) = mpsc::channel(4);
    let (images, frames) = mpsc::channel(1);
    let motion = Arc::new(PointerMotion::default());
    let sender = motion.clone();
    let task = tokio::spawn(async move {
        viewer_write_with(
            rx,
            sender,
            frames,
            &mut socket,
            |_| false,
            |frame| Some((frame, None)),
        )
        .await
    });
    let next_move = || {
        motion.update(InputEvent::MouseMove {
            monitor_id: 0,
            norm_x: 0.5,
            norm_y: 0.25,
        });
    };
    let receive = async {
        let first = packet(&mut reader, 1024).await.unwrap();
        assert!(matches!(
            decode_wire_message(&first).unwrap().0,
            WireMessage::Ping { .. }
        ));
        for _ in 1..MOTION_BURST_BEFORE_CLIPBOARD {
            next_move();
            packet(&mut reader, 1024).await.unwrap();
        }
        next_move();
        let mut prefix = [0];
        reader.read_exact(&mut prefix).await.unwrap();
        let ack = || {
            controls
                .try_send(WireMessage::AckState { epoch: 1 })
                .unwrap()
        };
        if !image_first {
            ack();
        }
        let png = b"\x89PNG\r\n\x1a\nimage";
        let image = encode_clipboard_image_chunks(7, 1, 1, png)
            .unwrap()
            .remove(0);
        images.try_send(Zeroizing::new(image)).unwrap();
        if image_first {
            ack();
        }
        let mut stream = prefix.as_slice().chain(&mut reader);
        let last_move = packet(&mut stream, 1024).await.unwrap();
        assert!(matches!(
            decode_wire_message(&last_move).unwrap().0,
            WireMessage::Input(InputEvent::MouseMove { .. })
        ));

        let mut prefix = [0];
        stream.read_exact(&mut prefix).await.unwrap();
        controls
            .try_send(WireMessage::Input(InputEvent::ReleaseAllKeys))
            .unwrap();
        let mut stream = prefix.as_slice().chain(stream);
        let ack = packet(&mut stream, 1024).await.unwrap();
        assert!(
            matches!(
                decode_wire_message(&ack),
                Ok((WireMessage::AckState { epoch: 1 }, _))
            ),
            "expected layout ACK before first image (image_first={image_first})"
        );
        let frame = packet(&mut stream, 1024).await.unwrap();
        let mut assembler = ClipboardImageAssembler::new();
        assert!(
            matches!(assembler.push_wire_frame(&frame), Ok(Some(image)) if image.png_bytes == png),
            "expected first image immediately after ACK (image_first={image_first})"
        );
        let later = packet(&mut stream, 1024).await.unwrap();
        assert!(
            matches!(
                decode_wire_message(&later),
                Ok((WireMessage::Input(InputEvent::ReleaseAllKeys), _))
            ),
            "expected later control after first image (image_first={image_first})"
        );
    };
    timeout(Duration::from_secs(1), receive).await.unwrap();
    task.abort();
}

#[tokio::test]
async fn viewer_write_preempts_8mib_clipboard_for_mouse_move_and_chunks_to_32kib() {
    use std::pin::Pin;
    use std::task::{Context, Poll};

    struct YieldOnFlush<W, F> {
        inner: W,
        yielded: bool,
        saw_clip_write: bool,
        on_clip_flush: Option<F>,
    }
    impl<W: AsyncWrite + Unpin, F: FnOnce() + Unpin> AsyncWrite for YieldOnFlush<W, F> {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            if buf.len() > 1024 {
                self.saw_clip_write = true;
            }
            Pin::new(&mut self.inner).poll_write(cx, buf)
        }
        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            if !self.yielded {
                self.yielded = true;
                if self.saw_clip_write {
                    if let Some(f) = self.on_clip_flush.take() {
                        f();
                    }
                }
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            self.yielded = false;
            Pin::new(&mut self.inner).poll_flush(cx)
        }
        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    // Build an 8 MiB valid PNG payload (64 x 128 KiB raw chunks from encode_clipboard_image_chunks).
    let mut png = Vec::with_capacity(MAX_CLIPBOARD_IMAGE_BYTES);
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    for i in 8..MAX_CLIPBOARD_IMAGE_BYTES {
        png.push((i.wrapping_mul(31) & 0xff) as u8);
    }
    let raw_chunks = encode_clipboard_image_chunks(42, 1920, 1080, &png).unwrap();
    assert_eq!(raw_chunks.len(), 64);

    let key_event = InputEvent::Key {
        scancode: 0x1e,
        extended: false,
        pressed: true,
        virtual_key: None,
    };
    let mouse_event = InputEvent::MouseMove {
        monitor_id: 0,
        norm_x: 0.42,
        norm_y: 0.73,
    };

    let (tx_wire, mut rx_wire) = tokio::io::duplex(256 * 1024);
    let (msg_tx, msg_rx) = mpsc::channel(16);
    let _keep_msg_tx = msg_tx.clone();
    let motion = Arc::new(PointerMotion::default());
    let (clip_tx, clip_rx) = mpsc::channel::<Zeroizing<Vec<u8>>>(2);

    // Inject Key + MouseMove deterministically while the first 32 KiB clipboard chunk is
    // mid-flush (with 3 more 32 KiB sub-chunks pending and 63 x 128 KiB chunks queued).
    let inject_motion = motion.clone();
    let inject_key = key_event.clone();
    let inject_mouse = mouse_event.clone();
    let mut yielding = YieldOnFlush {
        inner: tx_wire,
        yielded: false,
        saw_clip_write: false,
        on_clip_flush: Some(move || {
            inject_motion.update(inject_mouse);
            msg_tx.try_send(WireMessage::Input(inject_key)).unwrap();
        }),
    };

    let motion_writer = motion.clone();
    let writer_task = tokio::spawn(async move {
        viewer_write_with(
            msg_rx,
            motion_writer,
            clip_rx,
            &mut yielding,
            |_| false,
            |wire| Some((wire, None)),
        )
        .await
    });

    // Producer refills mpsc::channel(2) continuously just like clipboard.rs::send().
    let producer = tokio::spawn(async move {
        for chunk in raw_chunks {
            if clip_tx.send(Zeroizing::new(chunk)).await.is_err() {
                break;
            }
        }
        std::future::pending::<()>().await;
    });

    let mut assembler = ClipboardImageAssembler::new();
    let mut clip_chunks = 0usize;
    let mut max_data_len = 0usize;
    let mut clip_before_key: Option<usize> = None;
    let mut clip_before_mouse: Option<usize> = None;
    let mut assembled: Option<ClipboardImage> = None;

    timeout(Duration::from_secs(10), async {
        while assembled.is_none() || clip_before_key.is_none() || clip_before_mouse.is_none() {
            let bytes = packet(&mut rx_wire, MAX_FRAME_PAYLOAD_BYTES).await.unwrap();
            if is_clipboard_image_frame(&bytes) {
                let data_len = bytes.len() - FRAME_HEADER_LEN - CLIPBOARD_IMAGE_ENVELOPE_LEN;
                max_data_len = max_data_len.max(data_len);
                clip_chunks += 1;
                if let Some(image) = assembler.push_wire_frame(&bytes).unwrap() {
                    assembled = Some(image);
                }
            } else {
                match decode_wire_message(&bytes).unwrap().0 {
                    WireMessage::Ping { .. } => {}
                    WireMessage::Input(ev) if ev == key_event => {
                        clip_before_key = Some(clip_chunks);
                    }
                    WireMessage::Input(ev) if ev == mouse_event => {
                        clip_before_mouse = Some(clip_chunks);
                    }
                    other => panic!("unexpected frame: {other:?}"),
                }
            }
        }
    })
    .await
    .unwrap();

    producer.abort();
    writer_task.abort();

    assert!(
        max_data_len <= VIEWER_CLIPBOARD_IMAGE_CHUNK_BYTES,
        "expected <= 32 KiB chunks, got {max_data_len}"
    );
    assert_eq!(
        clip_chunks,
        MAX_CLIPBOARD_IMAGE_BYTES / VIEWER_CLIPBOARD_IMAGE_CHUNK_BYTES
    );
    // Injected mid-flush of chunk #1 (or initial Ping): both Key and MouseMove must preempt
    // immediately before chunk #2 (zero starvation across 256 chunks).
    assert!(
        clip_before_key.unwrap() <= 1,
        "key starved: {clip_before_key:?}"
    );
    assert!(
        clip_before_mouse.unwrap() <= 1,
        "mouse move starved: {clip_before_mouse:?}"
    );
    let image = assembled.unwrap();
    assert_eq!(image.sequence, 42);
    assert_eq!(image.width, 1920);
    assert_eq!(image.height, 1080);
    assert_eq!(image.png_bytes, png);
}

#[test]
fn viewer_extra_extensions_gates_hevc_on_both_codecs_and_preserves_v110_handshake() {
    let base = extensions();
    let v110_extra = viewer_extra_extensions(false, false);

    // Only hevc_supported && h264_supported advertises videoHevc.
    for (hevc, h264, expect) in [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (true, true, true),
    ] {
        let extra = viewer_extra_extensions(hevc, h264);
        assert!(extra.len() <= 16);
        assert_eq!(extra.iter().any(|e| e == EXT_VIDEO_HEVC), expect);
        assert!(!extra.iter().any(|e| e == EXT_AUDIO_OPUS));
        assert!(!extra.iter().any(|e| e == EXT_QUIC_TRANSPORT));
    }

    // v1.1.0 host does not echo videoHevc in HelloAck: negotiated list is byte-for-byte identical.
    let v110_from_v11_viewer = negotiate_viewer(&base, &v110_extra, false, true);
    let v110_from_v12_viewer = negotiate_viewer(&base, &v110_extra, true, true);
    assert_eq!(v110_from_v12_viewer, v110_from_v11_viewer);
    assert!(!hevc_negotiated(&v110_from_v12_viewer));

    // v1.2 host offering videoHevc negotiates it iff viewer supports both AND desktopState exists.
    let mut v12_host_extra = v110_extra.clone();
    v12_host_extra.push(EXT_VIDEO_HEVC.into());
    let negotiated = negotiate_viewer(&base, &v12_host_extra, true, true);
    assert!(hevc_negotiated(&negotiated));
    assert!(!hevc_negotiated(&negotiate_viewer(
        &base,
        &v12_host_extra,
        true,
        false
    )));

    // restrict_media_extensions drops videoHevc when desktopState is absent from base.
    let no_desktop: Vec<String> = base
        .iter()
        .filter(|e| e.as_str() != EXT_DESKTOP_STATE)
        .cloned()
        .collect();
    let restricted = negotiate_viewer(&no_desktop, &v12_host_extra, true, true);
    assert!(!hevc_negotiated(&restricted));
}

#[test]
fn assemblers_enforce_fail_closed_hevc_gating() {
    let hevc_frame = EncodedFrame {
        sequence: 11,
        monitor_id: 2,
        width: 1920,
        height: 1080,
        timestamp_ms: 99,
        codec: VideoCodec::HevcAnnexB,
        is_keyframe: true,
        rects: vec![],
        payload: [0x00, 0x00, 0x00, 0x01, 0x26, 0x01, 0xaa, 0xbb].repeat(32),
    };
    let h264_frame = EncodedFrame {
        codec: VideoCodec::H264AnnexB,
        ..hevc_frame.clone()
    };

    // Single-monitor (whole & fragmented): Fail-Closed when false, accepted when true.
    for chunk_limit in [usize::MAX, 128] {
        let hevc_parts = split_encoded_frame_chunks(&hevc_frame, chunk_limit).unwrap();
        let mut denied = single_assembler(false);
        let mut rejected = false;
        for part in &hevc_parts {
            if denied.push_wire_frame(part).is_err() {
                rejected = true;
                break;
            }
        }
        assert!(rejected, "unnegotiated HEVC must fail closed");

        let mut allowed = single_assembler(true);
        let mut decoded = None;
        for part in &hevc_parts {
            decoded = allowed.push_wire_frame(part).unwrap();
        }
        assert_eq!(decoded, Some(hevc_frame.clone()));

        let h264_parts = split_encoded_frame_chunks(&h264_frame, chunk_limit).unwrap();
        let mut h264_ok = single_assembler(false);
        let mut h264_decoded = None;
        for part in &h264_parts {
            h264_decoded = h264_ok.push_wire_frame(part).unwrap();
        }
        assert_eq!(h264_decoded, Some(h264_frame.clone()));
    }

    // Multi-monitor tagged (whole & fragmented): Fail-Closed when false, accepted when true.
    for chunk_limit in [usize::MAX, 128] {
        let hevc_parts = split_encoded_frame_chunks_tagged(&hevc_frame, chunk_limit).unwrap();
        let mut denied = tagged_assembler(false);
        let mut rejected = false;
        for part in &hevc_parts {
            if denied.push_wire_frame(part).is_err() {
                rejected = true;
                break;
            }
        }
        assert!(rejected, "unnegotiated tagged HEVC must fail closed");

        let mut allowed = tagged_assembler(true);
        let mut decoded = None;
        for part in &hevc_parts {
            decoded = allowed.push_wire_frame(part).unwrap();
        }
        assert_eq!(decoded, Some(hevc_frame.clone()));
    }
}

#[tokio::test]
async fn viewer_write_completes_8mib_clipboard_under_continuous_mouse_move_with_bounded_latency() {
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::task::{Context, Poll};

    // Re-arms `motion` on every single flush so MouseMove is permanently ready,
    // reproducing the exact starvation hazard of a biased select.
    struct FloodWriter<W> {
        inner: W,
        motion: Arc<PointerMotion>,
        active: Arc<AtomicBool>,
        seq: AtomicUsize,
    }
    impl<W: AsyncWrite + Unpin> AsyncWrite for FloodWriter<W> {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Pin::new(&mut self.inner).poll_write(cx, buf)
        }
        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            let res = Pin::new(&mut self.inner).poll_flush(cx);
            if matches!(res, Poll::Ready(Ok(()))) && self.active.load(Ordering::Relaxed) {
                let n = self.seq.fetch_add(1, Ordering::Relaxed);
                self.motion.update(InputEvent::MouseMove {
                    monitor_id: 0,
                    norm_x: ((n % 1000) as f32) / 1000.0,
                    norm_y: 0.5,
                });
            }
            res
        }
        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    let mut png = Vec::with_capacity(MAX_CLIPBOARD_IMAGE_BYTES);
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    for i in 8..MAX_CLIPBOARD_IMAGE_BYTES {
        png.push((i.wrapping_mul(17) & 0xff) as u8);
    }
    let raw_chunks = encode_clipboard_image_chunks(99, 2560, 1440, &png).unwrap();
    assert_eq!(raw_chunks.len(), 64);

    let (tx_wire, mut rx_wire) = tokio::io::duplex(512 * 1024);
    let (_msg_tx, msg_rx) = mpsc::channel(16);
    let motion = Arc::new(PointerMotion::default());
    let flood_active = Arc::new(AtomicBool::new(true));
    let (clip_tx, clip_rx) = mpsc::channel::<Zeroizing<Vec<u8>>>(4);

    // Seed initial mouse move and clipboard chunks before starting the writer.
    motion.update(InputEvent::MouseMove {
        monitor_id: 0,
        norm_x: 0.1,
        norm_y: 0.2,
    });
    let producer = tokio::spawn(async move {
        for chunk in raw_chunks {
            if clip_tx.send(Zeroizing::new(chunk)).await.is_err() {
                break;
            }
        }
        std::future::pending::<()>().await;
    });

    let mut flood_writer = FloodWriter {
        inner: tx_wire,
        motion: motion.clone(),
        active: flood_active.clone(),
        seq: AtomicUsize::new(1),
    };
    let writer_motion = motion.clone();
    let writer_task = tokio::spawn(async move {
        viewer_write_with(
            msg_rx,
            writer_motion,
            clip_rx,
            &mut flood_writer,
            |_| false,
            |wire| Some((wire, None)),
        )
        .await
    });

    let mut assembler = ClipboardImageAssembler::new();
    let mut clip_chunks = 0usize;
    let mut mouse_moves = 0usize;
    let mut cur_motion_streak = 0usize;
    let mut max_motion_streak = 0usize;
    let mut cur_clip_streak = 0usize;
    let mut max_clip_streak = 0usize;
    let mut assembled = None;

    timeout(Duration::from_secs(10), async {
        while assembled.is_none() {
            let bytes = packet(&mut rx_wire, MAX_FRAME_PAYLOAD_BYTES).await.unwrap();
            if is_clipboard_image_frame(&bytes) {
                clip_chunks += 1;
                cur_clip_streak += 1;
                max_clip_streak = max_clip_streak.max(cur_clip_streak);
                cur_motion_streak = 0;
                if let Some(image) = assembler.push_wire_frame(&bytes).unwrap() {
                    assembled = Some(image);
                }
            } else {
                match decode_wire_message(&bytes).unwrap().0 {
                    WireMessage::Ping { .. } => {}
                    WireMessage::Input(InputEvent::MouseMove { .. }) => {
                        mouse_moves += 1;
                        cur_motion_streak += 1;
                        max_motion_streak = max_motion_streak.max(cur_motion_streak);
                        cur_clip_streak = 0;
                    }
                    other => panic!("unexpected wire frame: {other:?}"),
                }
            }
        }
    })
    .await
    .expect("8 MiB clipboard upload must finish under endless MouseMove flood");

    flood_active.store(false, Ordering::Relaxed);
    producer.abort();
    writer_task.abort();

    assert_eq!(
        clip_chunks,
        MAX_CLIPBOARD_IMAGE_BYTES / VIEWER_CLIPBOARD_IMAGE_CHUNK_BYTES
    );
    assert!(
        mouse_moves >= clip_chunks,
        "expected interleaved mouse moves, got {mouse_moves}"
    );
    // Mouse latency upper bound: never waits behind more than 1 clipboard chunk (32 KiB).
    assert!(
        max_clip_streak <= 1,
        "mouse waited behind {max_clip_streak} consecutive clipboard chunks"
    );
    // Clipboard fairness upper bound: at most MOTION_BURST_BEFORE_CLIPBOARD (=8)
    // motions before yielding 1 chunk (allow +1 on first chunk before producer fills).
    assert!(
        max_motion_streak <= MOTION_BURST_BEFORE_CLIPBOARD + 1,
        "clipboard starved for {max_motion_streak} consecutive motions"
    );
    let image = assembled.unwrap();
    assert_eq!(image.sequence, 99);
    assert_eq!(image.png_bytes, png);
}

#[cfg(test)]
mod unattended_auth_tests {
    use super::*;

    const POPUP: AuthMode = AuthMode::HostApprovalPopup;
    const PIN: AuthMode = AuthMode::UnattendedPin;
    const OTP: AuthMode = AuthMode::TotpOnly;
    const CODE: AuthMode = AuthMode::OneTimeCode;

    #[test]
    fn a_policy_the_typed_factors_cannot_meet_fails_before_any_attempt() {
        // PIN + OTP host: the missing OTP is asked for before the PIN is spent.
        assert_eq!(
            unattended_preflight(PIN, vec![POPUP, PIN], true, false, false).unwrap_err(),
            OTP_REQUIRED
        );
        assert_eq!(
            unattended_preflight(PIN, vec![POPUP, PIN], true, false, true).unwrap(),
            [POPUP, PIN]
        );
        // OTP-only host: a PIN cannot sign in, with or without a code beside it.
        for has_otp in [false, true] {
            assert_eq!(
                unattended_preflight(PIN, vec![POPUP, OTP], true, false, has_otp).unwrap_err(),
                TOTP_ONLY_REQUIRED
            );
        }
        // A host from before v1.3 lists neither new mode.
        assert_eq!(
            unattended_preflight(OTP, vec![POPUP, PIN], false, false, true).unwrap_err(),
            TOTP_UNSUPPORTED
        );
        assert_eq!(
            unattended_preflight(CODE, vec![POPUP, PIN], false, false, false).unwrap_err(),
            OTC_UNAVAILABLE
        );
        for error in [
            OTP_REQUIRED,
            TOTP_ONLY_REQUIRED,
            TOTP_UNSUPPORTED,
            OTC_UNAVAILABLE,
        ] {
            assert!(error.starts_with("[td:"));
        }
    }

    #[test]
    fn an_active_code_or_a_listed_mode_lets_a_one_time_code_through() {
        let announced = unattended_preflight(CODE, vec![POPUP], false, true, false).unwrap();
        assert_eq!(resolve_auth_mode(CODE, &announced).unwrap(), (CODE, false));
        let listed = unattended_preflight(CODE, vec![POPUP, CODE], false, false, false).unwrap();
        assert_eq!(listed, [POPUP, CODE]);
        assert_eq!(resolve_auth_mode(OTP, &[POPUP, OTP]).unwrap(), (OTP, false));
    }

    #[test]
    fn hosts_without_the_new_policy_keep_their_old_answers() {
        // No unattended sign-in at all: the PIN still falls back to approval,
        // and a stray flag asks for nothing.
        for flag in [false, true] {
            let modes = unattended_preflight(PIN, vec![POPUP], flag, false, false).unwrap();
            assert_eq!(resolve_auth_mode(PIN, &modes).unwrap(), (POPUP, true));
        }
        // A host waiting for session recovery says so, whatever was typed.
        for mode in [PIN, OTP, CODE] {
            let modes =
                unattended_preflight(mode, vec![AuthMode::SessionResume], true, false, false)
                    .unwrap();
            assert!(resolve_auth_mode(mode, &modes)
                .unwrap_err()
                .starts_with("[td:session.reconnecting]"));
        }
        // Approval and remembered devices are never held to the unattended policy.
        for mode in [POPUP, AuthMode::RememberedDevice] {
            assert_eq!(
                unattended_preflight(mode, vec![POPUP, OTP], true, true, false).unwrap(),
                [POPUP, OTP]
            );
        }
    }

    #[test]
    fn typed_codes_are_normalized_or_refused() {
        let typed = |text: &str| Some(Zeroizing::new(text.to_owned()));
        assert!(take_otp(&mut None).unwrap().is_none());
        assert!(take_otp(&mut typed(" \t ")).unwrap().is_none());
        let mut slot = typed("123 456");
        assert_eq!(take_otp(&mut slot).unwrap().unwrap().as_str(), "123456");
        assert!(slot.is_none());
        for bad in ["12345", "1234567", "12a456", "１２３４５６"] {
            assert_eq!(take_otp(&mut typed(bad)).unwrap_err(), "Invalid OTP");
        }
        for (raw, code) in [("abcd-2345", "ABCD2345"), (" ABCD 2345 ", "ABCD2345")] {
            assert_eq!(take_one_time_code(typed(raw)).unwrap().as_str(), code);
        }
        for bad in ["", "ABCD234", "ABCD23456", "ABCD-234!", "가나다라마바사아"] {
            assert!(take_one_time_code(typed(bad)).is_none());
        }
        assert!(take_one_time_code(None).is_none());
    }

    #[test]
    fn the_viewer_asks_for_both_extensions_and_the_in_app_host_never_promises_a_pointer() {
        let viewer = viewer_extra_extensions(true, true);
        assert!(viewer.len() <= 16);
        for wanted in [EXT_GHOST_POINTER, EXT_AUTH_TOTP_OTC] {
            assert_eq!(viewer.iter().filter(|e| *e == wanted).count(), 1);
        }
        let in_app = inapp_host_extra_extensions();
        assert!(in_app.iter().any(|e| e == EXT_AUTH_TOTP_OTC));
        assert!(!in_app.iter().any(|e| e == EXT_GHOST_POINTER));
        let with_in_app = negotiate_viewer(&extensions(), &in_app, false, true);
        assert!(with_in_app.iter().any(|e| e == EXT_AUTH_TOTP_OTC));
        assert!(!ghost_pointer_negotiated(&with_in_app));
        // A service host draws the pointer and says so.
        let mut service = in_app;
        service.push(EXT_GHOST_POINTER.into());
        assert!(ghost_pointer_negotiated(&negotiate_viewer(
            &extensions(),
            &service,
            false,
            true
        )));
        // A host from before v1.3 negotiates exactly what it did.
        let legacy: Vec<String> = service
            .iter()
            .filter(|e| *e != EXT_GHOST_POINTER && *e != EXT_AUTH_TOTP_OTC)
            .cloned()
            .collect();
        let negotiated = negotiate_viewer(&extensions(), &legacy, false, true);
        assert!(!negotiated
            .iter()
            .any(|e| e == EXT_GHOST_POINTER || e == EXT_AUTH_TOTP_OTC));
    }

    fn viewer_info(view_only: bool, capabilities: Vec<String>) -> SessionInfoDto {
        let mut info = test_session().info;
        info.view_only = view_only;
        info.capabilities = capabilities;
        info
    }

    fn v13() -> Vec<String> {
        negotiate_viewer(&extensions(), &inapp_host_extra_extensions(), false, true)
    }

    #[test]
    fn host_view_survives_the_wire_and_ignores_unknown_text() {
        for (view_only, cap, view) in [
            (false, false, HostView::Control),
            (true, false, HostView::ViewOnly),
            (true, true, HostView::ViewOnlyCap),
            (false, true, HostView::ViewOnlyCap),
        ] {
            assert_eq!(HostView::new(view_only, cap), view);
            assert_eq!(HostView::parse(Some(view.as_str())), Some(view));
        }
        for unknown in [None, Some(""), Some("viewonly"), Some("future")] {
            assert_eq!(HostView::parse(unknown), None);
        }
    }

    #[tokio::test]
    async fn first_connection_shows_the_mode_the_host_settled_on() {
        // (viewer asked to watch, host mode, host cap) -> (shown, permanent limit)
        for (asked, host_view_only, host_cap, shown, limit) in [
            // A view-only one-time code used from the ordinary connect button.
            (false, true, true, true, true),
            // The owner's own switch: viewing now, liftable later.
            (false, true, false, true, false),
            // The user chose to watch. That is not a limit.
            (true, true, false, true, false),
            (true, false, false, true, false),
            (false, false, false, false, false),
        ] {
            let case = (asked, host_view_only, host_cap);
            let reply = crate::host::accepted_reply(
                &viewer_info(host_view_only, v13()),
                host_cap,
                None,
                None,
            );
            let (mut host, mut viewer) = tokio::io::duplex(4096);
            write(&mut host, reply).await.unwrap();
            let reply = auth_read(&mut viewer).await.unwrap();
            let (_, _, host_view) = reconnect::accepted(reply, &v13()).unwrap();

            let mut info = viewer_info(asked, v13());
            let (tx, mut rx) = mpsc::channel(4);
            let session =
                open_session(&mut info, host_view, false, tx, oneshot::channel().0).unwrap();
            // `info` is what the first `session_changed` publishes.
            assert_eq!(info.view_only, shown, "{case:?}");
            assert_eq!(session.info.view_only, shown, "{case:?}");
            assert_eq!(session.remember.view_only, limit, "{case:?}");
            // A host that reports its mode is never asked again.
            assert!(!session.view_probe && !session.control_requested);
            assert!(rx.try_recv().is_err());
        }
        // A limit already known to the viewer survives a host that grants control.
        let mut info = viewer_info(true, v13());
        let session = open_session(
            &mut info,
            Some(HostView::Control),
            true,
            mpsc::channel(1).0,
            oneshot::channel().0,
        )
        .unwrap();
        assert!(info.view_only && session.remember.view_only);
    }

    #[test]
    fn only_a_capped_view_blocks_the_viewer_from_asking_for_control() {
        for (view, blocked) in [(HostView::ViewOnlyCap, true), (HostView::ViewOnly, false)] {
            let state = AppState::default();
            let pending = state.reserve_viewer("node").unwrap();
            let id = pending.id.clone();
            let mut info = viewer_info(false, v13());
            info.session_id = id.clone();
            let (tx, _rx) = mpsc::channel(4);
            let session =
                open_session(&mut info, Some(view), false, tx, oneshot::channel().0).unwrap();
            pending.activate(session).unwrap();
            let asked = state.control(&id, ControlCommand::SetViewOnly { view_only: false });
            match asked {
                Err(error) => {
                    assert!(blocked && error.starts_with("[td:auth.rememberViewOnly]"));
                    assert!(state.info(&id).unwrap().unwrap().view_only);
                }
                Ok(next) => assert!(!blocked && !next.view_only),
            }
        }
    }

    #[test]
    fn a_silent_host_is_asked_and_its_refusal_is_not_an_alert_or_a_limit() {
        let open = |asked, paused, capabilities| {
            let mut info = viewer_info(asked, capabilities);
            info.privacy_paused = paused;
            let (tx, mut rx) = mpsc::channel(4);
            let session = open_session(&mut info, None, false, tx, oneshot::channel().0).unwrap();
            (session.view_probe, rx.try_recv().ok())
        };
        let ask = WireMessage::SessionControl(ControlCommand::SetViewOnly { view_only: false });
        assert_eq!(open(false, false, v13()), (true, Some(ask)));
        // A viewer that watches by choice must not gain control by asking.
        assert_eq!(open(true, false, v13()), (false, None));
        assert_eq!(open(false, true, v13()), (false, None));
        // Hosts from before v1.3 never refuse, so asking could lift a limit.
        assert_eq!(open(false, false, extensions()), (false, None));

        let refused = |state: &AppState, id: &str| {
            let (code, text) = (ErrorCode::Unauthorized, CONTROL_REFUSED);
            let silent = state.take_view_probe(id, code, text).unwrap();
            (silent, state.control_refused(id, code, text).unwrap())
        };
        let state = AppState::default();
        let pending = state.reserve_viewer("node").unwrap();
        let id = pending.id.clone();
        let mut info = viewer_info(false, v13());
        info.session_id = id.clone();
        let (tx, _rx) = mpsc::channel(16);
        let session = open_session(&mut info, None, false, tx, oneshot::channel().0).unwrap();
        pending.activate(session).unwrap();

        // An unrelated error does not use up the probe.
        assert!(!state
            .take_view_probe(&id, ErrorCode::Unauthorized, "Quick action rejected")
            .unwrap());
        let (silent, published) = refused(&state, &id);
        assert!(silent && published.unwrap().view_only);
        assert!(
            !state
                .lock()
                .unwrap()
                .viewer(&id)
                .unwrap()
                .remember
                .view_only
        );

        // The user's own request is answered with an alert as before.
        state
            .control(&id, ControlCommand::SetViewOnly { view_only: false })
            .unwrap();
        let (silent, published) = refused(&state, &id);
        assert!(!silent && published.unwrap().view_only);
    }

    #[test]
    fn a_user_request_takes_over_an_open_probe() {
        let state = AppState::default();
        let pending = state.reserve_viewer("node").unwrap();
        let id = pending.id.clone();
        let mut info = viewer_info(false, v13());
        info.session_id = id.clone();
        let (tx, _rx) = mpsc::channel(16);
        let session = open_session(&mut info, None, false, tx, oneshot::channel().0).unwrap();
        pending.activate(session).unwrap();
        state
            .control(&id, ControlCommand::SetViewOnly { view_only: false })
            .unwrap();
        assert!(!state
            .take_view_probe(&id, ErrorCode::Unauthorized, CONTROL_REFUSED)
            .unwrap());
    }

    #[tokio::test]
    async fn write_zeroizes_both_pin_and_otp_code_in_auth_request() {
        let mut both = WireMessage::AuthRequest {
            mode: AuthMode::UnattendedPin,
            pin_or_token: Some("super-secret-pin".into()),
            otp_code: Some("123456".into()),
            requester_label: "viewer".into(),
        };
        zeroize_wire_secrets(&mut both);
        match both {
            WireMessage::AuthRequest {
                pin_or_token,
                otp_code,
                ..
            } => {
                assert_eq!(pin_or_token.as_deref(), Some(""));
                assert_eq!(otp_code.as_deref(), Some(""));
            }
            _ => unreachable!(),
        }

        let mut otp_only = WireMessage::AuthRequest {
            mode: AuthMode::TotpOnly,
            pin_or_token: None,
            otp_code: Some("654321".into()),
            requester_label: "viewer".into(),
        };
        zeroize_wire_secrets(&mut otp_only);
        match otp_only {
            WireMessage::AuthRequest {
                pin_or_token,
                otp_code,
                ..
            } => {
                assert!(pin_or_token.is_none());
                assert_eq!(otp_code.as_deref(), Some(""));
            }
            _ => unreachable!(),
        }

        // Ensure `write()` encodes the full AuthRequest before wiping both secrets.
        let (mut tx, mut rx) = tokio::io::duplex(4096);
        write(
            &mut tx,
            WireMessage::AuthRequest {
                mode: AuthMode::UnattendedPin,
                pin_or_token: Some("secret-pin".into()),
                otp_code: Some("123456".into()),
                requester_label: "viewer".into(),
            },
        )
        .await
        .unwrap();
        let received = auth_read(&mut rx).await.unwrap();
        assert_eq!(
            received,
            WireMessage::AuthRequest {
                mode: AuthMode::UnattendedPin,
                pin_or_token: Some("secret-pin".into()),
                otp_code: Some("123456".into()),
                requester_label: "viewer".into(),
            }
        );
    }
}

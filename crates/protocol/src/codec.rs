use super::*;
use bytes::{Buf, BufMut};
use std::io::{self, Write};

pub(super) fn check_len(len: usize, max: usize) -> Result<(), ProtocolError> {
    if len > max {
        return Err(ProtocolError::PayloadTooLarge { len, max });
    }
    Ok(())
}

// Stop the serializer before it can allocate an unbounded intermediate payload.
struct JsonBuffer {
    bytes: Vec<u8>,
    limit: usize,
    overflow: Option<usize>,
}

impl Write for JsonBuffer {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let end = self.bytes.len().saturating_add(data.len());
        if end > self.limit {
            self.overflow = Some(end);
            return Err(io::Error::other("JSON size limit exceeded"));
        }
        self.bytes.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

const JSON_INITIAL_CAPACITY: usize = 256;

fn json_frame<T: Serialize>(msg: &T, prefix: usize, max: usize) -> Result<Vec<u8>, ProtocolError> {
    let mut bytes = Vec::with_capacity(prefix + JSON_INITIAL_CAPACITY.min(max));
    bytes.resize(prefix, 0);
    let mut buffer = JsonBuffer {
        bytes,
        limit: max + prefix,
        overflow: None,
    };
    serde_json::to_writer(&mut buffer, msg).map_err(|e| match buffer.overflow {
        Some(end) => ProtocolError::PayloadTooLarge {
            len: end - prefix,
            max,
        },
        None => ProtocolError::Serialization(e.to_string()),
    })?;
    Ok(buffer.bytes)
}

fn parse_json<T: serde::de::DeserializeOwned>(payload: &[u8]) -> Result<T, ProtocolError> {
    serde_json::from_slice(payload).map_err(|e| ProtocolError::Serialization(e.to_string()))
}

pub fn encode_ipc_message<T: Serialize>(msg: &T) -> Result<Vec<u8>, ProtocolError> {
    let mut out = json_frame(msg, 4, MAX_IPC_MESSAGE_BYTES)?;
    let len = (out.len() - 4) as u32;
    out[..4].copy_from_slice(&len.to_be_bytes());
    Ok(out)
}

pub fn decode_ipc_message<T: serde::de::DeserializeOwned>(
    bytes: &[u8],
) -> Result<(T, usize), ProtocolError> {
    let mut input = bytes;
    if input.len() < 4 {
        return Err(ProtocolError::TruncatedFrame);
    }
    let len = input.get_u32() as usize;
    check_len(len, MAX_IPC_MESSAGE_BYTES)?;
    let payload = input.get(..len).ok_or(ProtocolError::TruncatedFrame)?;
    Ok((parse_json(payload)?, len + 4))
}

fn kind(msg: &WireMessage) -> FrameKind {
    match msg {
        WireMessage::Input(_) => FrameKind::Input,
        WireMessage::ClipboardText { .. } | WireMessage::ClipboardFiles { .. } => {
            FrameKind::Clipboard
        }
        WireMessage::Ping { .. } | WireMessage::Pong { .. } => FrameKind::Heartbeat,
        WireMessage::Error { .. } => FrameKind::Error,
        _ => FrameKind::Control,
    }
}

pub(super) fn header(mut out: &mut [u8], kind: FrameKind) {
    let len = (out.len() - FRAME_HEADER_LEN) as u32;
    out.put_slice(&FRAME_MAGIC);
    out.put_u16(PROTOCOL_VERSION);
    out.put_u8(kind as u8);
    out.put_u8(0);
    out.put_u32(len);
}

fn payload_limit(kind: FrameKind) -> usize {
    match kind {
        FrameKind::FileData => MAX_FILE_CHUNK_BYTES + 8,
        FrameKind::Input => 2 * 1024,
        _ => MAX_FRAME_PAYLOAD_BYTES,
    }
}

pub fn decode_frame_header(bytes: &[u8]) -> Result<FrameHeader, ProtocolError> {
    decode_frame_header_with_flags(bytes, false)
}

/// A fragmented frame must use the selected envelope. Unfragmented frames use no flags.
pub fn decode_frame_header_with_flags(
    mut bytes: &[u8],
    tagged: bool,
) -> Result<FrameHeader, ProtocolError> {
    if bytes.len() < FRAME_HEADER_LEN {
        return Err(ProtocolError::TruncatedFrame);
    }
    if bytes[..4] != FRAME_MAGIC {
        return Err(ProtocolError::InvalidMagic);
    }
    bytes.advance(4);
    let version = bytes.get_u16();
    if version != PROTOCOL_VERSION {
        return Err(ProtocolError::UnsupportedVersion(version));
    }
    let kind = match bytes.get_u8() {
        1 => FrameKind::Control,
        2 => FrameKind::Video,
        3 => FrameKind::Input,
        4 => FrameKind::Clipboard,
        5 => FrameKind::Heartbeat,
        6 => FrameKind::Error,
        7 => FrameKind::FileData,
        n => return Err(ProtocolError::InvalidFrameKind(n)),
    };
    let h = FrameHeader {
        version,
        kind,
        flags: bytes.get_u8(),
        payload_len: bytes.get_u32(),
    };
    let required = FRAME_FLAG_CHUNKED | if tagged { FRAME_FLAG_MONITOR_TAGGED } else { 0 };
    if h.flags != 0 && (kind != FrameKind::Video || h.flags & !FRAME_FLAG_CHUNK_LAST != required) {
        return Err(ProtocolError::Serialization(
            "unsupported frame flags".into(),
        ));
    }
    check_len(h.payload_len as usize, payload_limit(kind))?;
    Ok(h)
}

pub(super) fn split(bytes: &[u8]) -> Result<(FrameHeader, &[u8]), ProtocolError> {
    split_with_flags(bytes, false)
}

pub(super) fn split_with_flags(
    bytes: &[u8],
    tagged: bool,
) -> Result<(FrameHeader, &[u8]), ProtocolError> {
    let h = decode_frame_header_with_flags(bytes, tagged)?;
    let bytes = &bytes[FRAME_HEADER_LEN..];
    let len = h.payload_len as usize;
    Ok((h, bytes.get(..len).ok_or(ProtocolError::TruncatedFrame)?))
}

pub fn encode_wire_message(msg: &WireMessage) -> Result<Vec<u8>, ProtocolError> {
    validate_message(msg)?;
    let kind = kind(msg);
    let mut out = json_frame(msg, FRAME_HEADER_LEN, payload_limit(kind))?;
    header(&mut out, kind);
    Ok(out)
}

fn decode_wire_payload(
    h: FrameHeader,
    payload: &[u8],
) -> Result<(WireMessage, usize), ProtocolError> {
    if matches!(h.kind, FrameKind::Video | FrameKind::FileData)
        || (h.kind == FrameKind::Clipboard && payload.starts_with(&CLIPBOARD_IMAGE_MAGIC))
    {
        return Err(ProtocolError::InvalidFrameKind(h.kind as u8));
    }
    let msg = parse_json(payload)?;
    if kind(&msg) != h.kind {
        return Err(ProtocolError::InvalidFrameKind(h.kind as u8));
    }
    // Legacy subscriptions and chords are rejected by the host in-band.
    // New display control messages must be validated in both directions.
    if !matches!(msg, WireMessage::SessionControl(_) | WireMessage::Input(_)) {
        validate_message(&msg)?;
    }
    Ok((msg, FRAME_HEADER_LEN + payload.len()))
}

pub fn decode_wire_message(bytes: &[u8]) -> Result<(WireMessage, usize), ProtocolError> {
    let (h, payload) = split(bytes)?;
    decode_wire_payload(h, payload)
}

const MAX_EXTRA_EXTENSIONS: usize = 16;
const _: () = assert!(ALL_EXTRA_EXTENSIONS.len() <= MAX_EXTRA_EXTENSIONS);

fn valid_extensions(values: &[String], limit: usize) -> bool {
    values.len() <= limit
        && values.iter().enumerate().all(|(i, v)| {
            (1..=32).contains(&v.len())
                && v.bytes().all(|b| b.is_ascii_graphic())
                && !values[..i].contains(v)
        })
}

fn valid_reveal_id(id: &str) -> bool {
    (1..=128).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_graphic())
}

fn valid_request_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn valid_mode_code(code: &Option<String>) -> bool {
    code.as_deref().is_none_or(|s| {
        matches!(
            s,
            "viewOnly"
                | "secureDesktop"
                | "privacyPaused"
                | "unknownMonitor"
                | "unsupportedMode"
                | "pendingConfirm"
                | "confirmTimeout"
                | "applyFailed"
        )
    })
}

fn layout_ids(ids: &[u32], max: usize, monitors: &[MonitorInfo]) -> bool {
    ids.len() <= max
        && ids
            .iter()
            .enumerate()
            .all(|(i, id)| !ids[..i].contains(id) && monitors.iter().any(|m| m.id == *id))
}

fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn is_bad_label_char(c: char) -> bool {
    c.is_control() || is_bidi_control(c)
}

fn is_bad_clipboard_file_char(c: char) -> bool {
    is_bad_label_char(c) || matches!(c, '/' | '\\')
}

fn validate_message(msg: &WireMessage) -> Result<(), ProtocolError> {
    let valid = match msg {
        WireMessage::Hello {
            extensions,
            extra_extensions,
            ..
        }
        | WireMessage::HelloAck {
            extensions,
            extra_extensions,
            ..
        } => {
            valid_extensions(extensions, 8)
                && !extensions.iter().any(|v| {
                    matches!(
                        v.as_str(),
                        EXT_DISPLAY_MODE
                            | EXT_HOST_CURTAIN
                            | EXT_HOST_PRIVACY_PAUSE
                            | EXT_VIDEO_HEVC
                            | EXT_AUDIO_OPUS
                            | EXT_QUIC_TRANSPORT
                            | EXT_GHOST_POINTER
                            | EXT_AUTH_TOTP_OTC
                            | EXT_HOST_CURSOR_STATE
                            | EXT_SUPPRESS_EDGE_SNAP
                            | EXT_REMOTE_FILE_HANDOFF
                    )
                })
                && valid_extensions(extra_extensions, MAX_EXTRA_EXTENSIONS)
                && !extra_extensions.iter().any(|v| extensions.contains(v))
        }
        WireMessage::AuthRequest { otp_code, .. } => otp_code
            .as_deref()
            .is_none_or(|code| code.len() == 6 && code.bytes().all(|b| b.is_ascii_digit())),
        WireMessage::PointerPing { norm_x, norm_y, .. } => *norm_x <= 10_000 && *norm_y <= 10_000,
        WireMessage::VideoCodecFeedback { failed_codec, .. } => failed_codec.is_annex_b(),
        WireMessage::ClipboardFiles { batch_id, files } => {
            valid_request_id(batch_id)
                && files.len() <= MAX_CLIPBOARD_FILES
                && files.iter().enumerate().all(|(i, file)| {
                    (1..=255).contains(&file.file_name.chars().count())
                        && !file.file_name.chars().any(is_bad_clipboard_file_char)
                        && !files[..i].iter().any(|other| other.item_id == file.item_id)
                })
        }
        WireMessage::RevealReceivedFile { transfer_id } => valid_reveal_id(transfer_id),
        WireMessage::HandOffReceivedFile {
            transfer_id,
            action,
        } => {
            valid_reveal_id(transfer_id)
                && match action {
                    FileHandOff::CopyPath => true,
                    FileHandOff::Drop { norm_x, norm_y, .. } => {
                        *norm_x <= 10_000 && *norm_y <= 10_000
                    }
                }
        }
        WireMessage::RevealReceivedFileResult {
            transfer_id,
            reason,
            ..
        }
        | WireMessage::HandOffReceivedFileResult {
            transfer_id,
            reason,
            ..
        } => {
            valid_reveal_id(transfer_id)
                && reason.as_deref().is_none_or(|r| {
                    (1..=64).contains(&r.len()) && r.bytes().all(|b| (0x20..=0x7e).contains(&b))
                })
        }
        WireMessage::HostFilePick { transfer_id, token } => {
            transfer_id.len() == 32
                && transfer_id.bytes().all(|b| b.is_ascii_hexdigit())
                && token.len() == 64
                && token.bytes().all(|b| b.is_ascii_hexdigit())
        }
        WireMessage::FilePullRequest {
            transfer_id,
            batch_id,
            ..
        } => valid_request_id(transfer_id) && valid_request_id(batch_id),
        WireMessage::DesktopStateChanged {
            desktop,
            controllable,
            uipi_blocked,
            ..
        } => {
            !controllable
                || (matches!(*desktop, DesktopKind::Default | DesktopKind::Winlogon)
                    && !uipi_blocked)
        }
        WireMessage::MonitorLayoutChanged {
            monitors,
            active_ids,
            managed_ids,
            availability,
            vdd_unavailable_reason,
            ..
        } => {
            monitors.len() <= 64
                && vdd_unavailable_reason.as_deref().is_none_or(|reason| {
                    matches!(
                        reason,
                        "notInstalled"
                            | "policyDisabled"
                            | "noFreeSlot"
                            | "restartRequired"
                            | "enumerationError"
                    )
                })
                && monitors.iter().enumerate().all(|(i, m)| {
                    m.name.len() <= 512
                        && m.width > 0
                        && m.height > 0
                        && !monitors[..i].iter().any(|prev| prev.id == m.id)
                })
                && layout_ids(active_ids, MAX_ACTIVE_MONITORS, monitors)
                && layout_ids(managed_ids, 8, monitors)
                && match availability {
                    DisplayAvailability::Ready => !active_ids.is_empty(),
                    DisplayAvailability::WaitingDisplay => {
                        monitors.is_empty() && active_ids.is_empty()
                    }
                    DisplayAvailability::DesktopHeld => true,
                }
        }
        WireMessage::WindowMove { request } => request.valid(),
        WireMessage::WindowMoveResult { result } => result.valid(),
        WireMessage::ListDisplayModes { request_id, .. }
        | WireMessage::ConfirmDisplayMode { request_id, .. }
        | WireMessage::RevertDisplayMode { request_id, .. }
        | WireMessage::SetHostCurtain { request_id, .. } => valid_request_id(request_id),
        WireMessage::DisplayModes {
            request_id,
            current,
            original,
            modes,
            code,
            ..
        } => {
            valid_request_id(request_id)
                && modes.len() <= MAX_DISPLAY_MODES
                && modes
                    .iter()
                    .chain(current)
                    .chain(original)
                    .all(DisplayModeOption::is_valid)
                && valid_mode_code(code)
        }
        WireMessage::DisplayModeResult {
            request_id,
            current,
            pending_confirm,
            confirm_secs,
            ok,
            reverted,
            code,
            ..
        } => {
            valid_request_id(request_id)
                && current.iter().all(DisplayModeOption::is_valid)
                && valid_mode_code(code)
                && if *pending_confirm {
                    *ok && !reverted && *confirm_secs == DISPLAY_MODE_CONFIRM_SECS
                } else {
                    *confirm_secs == 0
                }
        }
        WireMessage::HostCurtainState {
            request_id,
            active,
            allowed,
            reason,
        } => {
            request_id.as_deref().is_none_or(valid_request_id)
                && (!active || *allowed)
                && reason.as_deref().is_none_or(|s| {
                    matches!(
                        s,
                        "disabledByHost"
                            | "viewOnly"
                            | "secureDesktop"
                            | "privacyPaused"
                            | "unsupportedOs"
                            | "localEscape"
                            | "applyFailed"
                    )
                })
        }
        WireMessage::HostPrivacyState { .. } | WireMessage::HostCursorState { .. } => true,
        WireMessage::SetDisplayMode {
            request_id,
            width,
            height,
            refresh_hz,
            ..
        }
        | WireMessage::AddVirtualMonitor {
            request_id,
            width,
            height,
            refresh_hz,
            ..
        } => {
            valid_request_id(request_id)
                && DisplayModeOption {
                    width: *width,
                    height: *height,
                    refresh_hz: *refresh_hz,
                }
                .is_valid()
        }
        WireMessage::RemoveVirtualMonitor { request_id, .. } => valid_request_id(request_id),
        WireMessage::VirtualDisplayResult {
            request_id, code, ..
        } => {
            valid_request_id(request_id)
                && code
                    .as_ref()
                    .is_none_or(|s| s.chars().count() <= 64 && !s.chars().any(char::is_control))
        }
        WireMessage::Input(InputEvent::KeyChord { steps }) => !is_forbidden_key_chord(steps),
        WireMessage::SessionControl(ControlCommand::SetActiveMonitors { monitor_ids })
        | WireMessage::ActiveMonitors { monitor_ids, .. } => {
            (1..=MAX_ACTIVE_MONITORS).contains(&monitor_ids.len())
                && monitor_ids
                    .iter()
                    .enumerate()
                    .all(|(i, id)| !monitor_ids[..i].contains(id))
        }
        _ => true,
    };
    if !valid {
        return Err(ProtocolError::Serialization(
            "invalid handshake, input or display control".into(),
        ));
    }
    Ok(())
}

pub fn decode_pre_auth_wire_message(bytes: &[u8]) -> Result<(WireMessage, usize), ProtocolError> {
    let h = decode_frame_header(bytes)?;
    check_len(h.payload_len as usize, MAX_PRE_AUTH_PAYLOAD_BYTES)?;
    if !matches!(h.kind, FrameKind::Control | FrameKind::Error) {
        return Err(ProtocolError::InvalidFrameKind(h.kind as u8));
    }
    let payload = bytes[FRAME_HEADER_LEN..]
        .get(..h.payload_len as usize)
        .ok_or(ProtocolError::TruncatedFrame)?;
    let (msg, n) = decode_wire_payload(h, payload)?;
    let allowed = match &msg {
        WireMessage::Hello {
            protocol_version,
            client_name,
            peer_id,
            capabilities,
            ..
        } => {
            *protocol_version == PROTOCOL_VERSION
                && client_name.len() <= 256
                && peer_id.len() <= 256
                && capabilities.len() <= 32
        }
        WireMessage::HelloAck {
            protocol_version,
            host_name,
            host_fingerprint_sha256,
            auth_modes,
            totp_required_with_pin,
            one_time_code_active,
            monitors,
            extensions,
            extra_extensions,
            ..
        } => {
            let uses_otp = *totp_required_with_pin
                || *one_time_code_active
                || auth_modes.contains(&AuthMode::TotpOnly)
                || auth_modes.contains(&AuthMode::OneTimeCode);
            *protocol_version == PROTOCOL_VERSION
                && host_name.len() <= 256
                && host_fingerprint_sha256.len() <= 128
                && auth_modes.len() <= 8
                && (!auth_modes.contains(&AuthMode::SessionResume)
                    || extensions.iter().any(|ext| ext == EXT_SESSION_RESUME))
                && (!auth_modes.contains(&AuthMode::RememberedDevice)
                    || extra_extensions
                        .iter()
                        .any(|ext| ext == EXT_REMEMBER_DEVICE))
                && (!uses_otp || extra_extensions.iter().any(|ext| ext == EXT_AUTH_TOTP_OTC))
                && monitors.len() <= 64
                && monitors.iter().all(|m| m.name.len() <= 512)
        }
        WireMessage::AuthRequest {
            mode,
            pin_or_token,
            requester_label,
            ..
        } => {
            (*mode != AuthMode::RememberedDevice
                || pin_or_token
                    .as_ref()
                    .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())))
                && pin_or_token.as_ref().is_none_or(|s| s.len() <= 1024)
                && requester_label.chars().count() <= 64
                && !requester_label.chars().any(is_bad_label_char)
        }
        WireMessage::AuthResponse {
            session_id,
            reason,
            status,
            resume_token,
            remember_until_unix,
            ..
        } => {
            session_id.as_ref().is_none_or(|s| s.len() <= 256)
                && reason.as_ref().is_none_or(|s| s.len() <= 1024)
                && remember_until_unix
                    .is_none_or(|until| *status == AuthStatus::Accepted && until > 0)
                && resume_token.as_ref().is_none_or(|token| {
                    *status == AuthStatus::Accepted && (1..=1024).contains(&token.len())
                })
        }
        // This validates framing only. The owner of the auxiliary TLS stream
        // must bind the one-use token to the authenticated session and peer.
        WireMessage::FileStreamAttach {
            session_id,
            transfer_id,
            token,
        } => [session_id, transfer_id, token]
            .iter()
            .all(|s| (1..=256).contains(&s.len()) && s.bytes().all(|v| v.is_ascii_graphic())),
        WireMessage::Error { message, .. } => message.len() <= 1024,
        _ => false,
    };
    if !allowed {
        return Err(ProtocolError::Serialization(
            "invalid pre-authentication message".into(),
        ));
    }
    Ok((msg, n))
}

// V1 video: sequence, monitor, width, height, timestamp, codec, keyframe,
// rect count (u32), six big-endian u32s per rect, then the remaining bytes.
pub(super) const VIDEO_HEADER: usize = 34;
pub(super) const RECT_SIZE: usize = 24;
const MAX_VIDEO_RECTS: usize = 1 << 16;
const MAX_VIDEO_DIM: u32 = 16_384;

fn bgra_bytes(width: u32, height: u32) -> Result<usize, ProtocolError> {
    (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| ProtocolError::Serialization("video size overflow".into()))
}

pub(super) fn check_rect(
    rect: &DirtyRect,
    width: u32,
    height: u32,
    data_len: usize,
) -> Result<(), ProtocolError> {
    if rect.width == 0
        || rect.height == 0
        || rect.x.checked_add(rect.width).is_none_or(|v| v > width)
        || rect.y.checked_add(rect.height).is_none_or(|v| v > height)
        || rect
            .data_offset
            .checked_add(rect.data_len)
            .is_none_or(|v| v as usize > data_len)
    {
        return Err(ProtocolError::Serialization(
            "invalid video rectangle".into(),
        ));
    }
    Ok(())
}

/// Enforces Fail-Closed codec gating: `VideoCodec::HevcAnnexB` is rejected
/// unless `EXT_VIDEO_HEVC` was negotiated for the session.
pub fn validate_video_codec_negotiated(
    codec: VideoCodec,
    hevc_negotiated: bool,
) -> Result<(), ProtocolError> {
    if codec == VideoCodec::HevcAnnexB && !hevc_negotiated {
        return Err(ProtocolError::Serialization(
            "unnegotiated video codec".into(),
        ));
    }
    Ok(())
}

/// Wire codec transitions are only valid on keyframes (`is_keyframe == true`).
pub fn validate_codec_transition(
    previous: Option<VideoCodec>,
    next: VideoCodec,
    is_keyframe: bool,
) -> Result<(), ProtocolError> {
    if let Some(prev) = previous {
        if prev != next && !is_keyframe {
            return Err(ProtocolError::Serialization(
                "video codec transition requires keyframe".into(),
            ));
        }
    }
    Ok(())
}

pub fn encode_encoded_frame(frame: &EncodedFrame) -> Result<Vec<u8>, ProtocolError> {
    let mut out = encode_video(frame, MAX_FRAME_PAYLOAD_BYTES, FRAME_HEADER_LEN)?;
    header(&mut out, FrameKind::Video);
    Ok(out)
}

/// Encodes a video frame after verifying that `frame.codec` is allowed under
/// the session's `EXT_VIDEO_HEVC` negotiation state (Fail-Closed).
pub fn encode_video_frame(
    frame: &EncodedFrame,
    hevc_negotiated: bool,
) -> Result<Vec<u8>, ProtocolError> {
    validate_video_codec_negotiated(frame.codec, hevc_negotiated)?;
    encode_encoded_frame(frame)
}

// Viewer IPC carries the reassembled 34-byte header, table and data without TNDK.
pub fn encode_video_payload(frame: &EncodedFrame) -> Result<Vec<u8>, ProtocolError> {
    encode_video(frame, MAX_ASSEMBLED_BYTES, 0)
}

const VIDEO_ALLOCATION_FAILED: &str = "video allocation failed";

impl ProtocolError {
    /// The video was dropped locally, not rejected as an invalid wire message.
    pub fn is_video_allocation_failure(&self) -> bool {
        matches!(self, Self::Serialization(reason) if reason == VIDEO_ALLOCATION_FAILED)
    }
}

pub(super) fn video_buffer<T>(capacity: usize) -> Result<Vec<T>, ProtocolError> {
    let mut buffer = Vec::new();
    buffer
        .try_reserve_exact(capacity)
        .map_err(|_| ProtocolError::Serialization(VIDEO_ALLOCATION_FAILED.into()))?;
    Ok(buffer)
}

fn encode_video(frame: &EncodedFrame, max: usize, prefix: usize) -> Result<Vec<u8>, ProtocolError> {
    let len = video_len(frame, max)?;
    let total = prefix
        .checked_add(len)
        .ok_or_else(|| ProtocolError::Serialization("video size overflow".into()))?;
    let mut out = video_buffer(total)?;
    out.resize(prefix, 0);
    put_video_metadata(&mut out, frame)?;
    out.extend_from_slice(&frame.payload);
    Ok(out)
}

pub(super) fn video_len(frame: &EncodedFrame, max: usize) -> Result<usize, ProtocolError> {
    let len = VIDEO_HEADER
        .saturating_add(frame.rects.len().saturating_mul(RECT_SIZE))
        .saturating_add(frame.payload.len());
    check_len(len, max)?;
    Ok(len)
}

pub(super) fn put_video_metadata(
    out: &mut Vec<u8>,
    frame: &EncodedFrame,
) -> Result<(), ProtocolError> {
    if frame.codec.is_annex_b() && !frame.rects.is_empty() {
        return Err(ProtocolError::Serialization(
            "annex-b video frame must not carry rectangles".into(),
        ));
    }
    out.put_u64(frame.sequence);
    out.put_u32(frame.monitor_id);
    out.put_u32(frame.width);
    out.put_u32(frame.height);
    out.put_u64(frame.timestamp_ms);
    out.put_u8(frame.codec.wire_code());
    out.put_u8(frame.is_keyframe.into());
    out.put_u32(frame.rects.len() as u32);
    for r in &frame.rects {
        check_rect(r, frame.width, frame.height, frame.payload.len())?;
        for value in [r.x, r.y, r.width, r.height, r.data_offset, r.data_len] {
            out.put_u32(value);
        }
    }
    Ok(())
}

/// Decodes a legacy v1 video frame (`allow_hevc = false`, Fail-Closed against
/// unnegotiated `VideoCodec::HevcAnnexB`). Use [`decode_video_frame`] once
/// `EXT_VIDEO_HEVC` has been negotiated.
pub fn decode_encoded_frame(bytes: &[u8]) -> Result<(EncodedFrame, usize), ProtocolError> {
    decode_video_frame(bytes, false)
}

/// Decodes a video frame enforcing the session's `EXT_VIDEO_HEVC` negotiation
/// state (Fail-Closed when `hevc_negotiated == false`).
pub fn decode_video_frame(
    bytes: &[u8],
    hevc_negotiated: bool,
) -> Result<(EncodedFrame, usize), ProtocolError> {
    let (h, input) = split(bytes)?;
    if h.flags != 0 {
        return Err(ProtocolError::Serialization(
            "video chunk requires assembler".into(),
        ));
    }
    if h.kind != FrameKind::Video {
        return Err(ProtocolError::InvalidFrameKind(h.kind as u8));
    }
    Ok((
        decode_video_payload_negotiated(input, hevc_negotiated)?,
        FRAME_HEADER_LEN + input.len(),
    ))
}

/// Decodes a v1 video payload (`allow_hevc = false`, Fail-Closed). Use
/// [`decode_video_payload_negotiated`] for sessions that negotiated `EXT_VIDEO_HEVC`.
pub fn decode_video_payload(input: &[u8]) -> Result<EncodedFrame, ProtocolError> {
    decode_video_payload_negotiated(input, false)
}

pub fn decode_video_payload_negotiated(
    input: &[u8],
    hevc_negotiated: bool,
) -> Result<EncodedFrame, ProtocolError> {
    VideoDecoder::decode(input, hevc_negotiated, &mut None)
}

// Read directly into the final vectors. Only a partial header or rectangle
// needs scratch space, even if a chunk ends in the middle of a field.
pub(super) struct VideoDecoder {
    total: usize,
    allow_hevc: bool,
    scratch: [u8; VIDEO_HEADER],
    used: usize,
    rects_left: usize,
    bytes_left: usize,
    canvas_budget: usize,
    decoded_bytes: usize,
    frame: Option<EncodedFrame>,
    discarded: bool,
}

// Grow only for received data. Cap geometric growth at the validated length
// so spare capacity cannot exceed the monitor's assembly budget.
fn append_received<T: Copy>(
    items: &mut Vec<T>,
    data: &[T],
    remaining: usize,
) -> Result<(), std::collections::TryReserveError> {
    let required = items.len() + data.len();
    if required > items.capacity() {
        let limit = items.len() + remaining;
        let target = required.max(items.capacity().saturating_mul(2)).min(limit);
        items.try_reserve_exact(target - items.len())?;
    }
    items.extend_from_slice(data);
    Ok(())
}

impl VideoDecoder {
    #[cfg(test)]
    pub(super) fn capacities(&self) -> (usize, usize) {
        let frame = self.frame.as_ref().unwrap();
        (frame.rects.capacity(), frame.payload.capacity())
    }

    pub(super) fn new(total: usize, allow_hevc: bool) -> Result<Self, ProtocolError> {
        check_len(total, MAX_ASSEMBLED_BYTES)?;
        if total < VIDEO_HEADER {
            return Err(ProtocolError::TruncatedFrame);
        }
        Ok(Self {
            total,
            allow_hevc,
            scratch: [0; VIDEO_HEADER],
            used: 0,
            rects_left: 0,
            bytes_left: 0,
            canvas_budget: 0,
            decoded_bytes: 0,
            frame: None,
            discarded: false,
        })
    }

    pub(super) fn decode(
        input: &[u8],
        allow_hevc: bool,
        dropped: &mut Option<EncodedFrame>,
    ) -> Result<EncodedFrame, ProtocolError> {
        let mut decoder = Self::new(input.len(), allow_hevc)?;
        decoder.append(input)?;
        decoder.finish(dropped)
    }

    // Keep parsing the rest of a dropped picture. Neither a malformed rectangle
    // nor an invalid chunk sequence may be hidden by local memory pressure.
    pub(super) fn settle_append(&mut self, result: Result<(), std::collections::TryReserveError>) {
        if result.is_err() {
            self.discarded = true;
            if let Some(frame) = &mut self.frame {
                frame.rects = Vec::new();
                frame.payload = Vec::new();
            }
        }
    }

    pub(super) fn header(&self) -> Option<&EncodedFrame> {
        self.frame.as_ref()
    }

    pub(super) fn append(&mut self, mut input: &[u8]) -> Result<(), ProtocolError> {
        while !input.is_empty() {
            let size = match &mut self.frame {
                None => VIDEO_HEADER,
                Some(_) if self.rects_left != 0 => RECT_SIZE,
                Some(frame) => {
                    check_len(input.len(), self.bytes_left)?;
                    if !self.discarded {
                        let result = append_received(&mut frame.payload, input, self.bytes_left);
                        self.settle_append(result);
                    }
                    self.bytes_left -= input.len();
                    break;
                }
            };
            let take = input.len().min(size - self.used);
            self.scratch[self.used..self.used + take].copy_from_slice(&input[..take]);
            self.used += take;
            input = &input[take..];
            if self.used != size {
                break;
            }
            self.used = 0;
            let mut field = &self.scratch[..size];
            if let Some(frame) = &mut self.frame {
                // Partial chunks use only scratch space. Reject oversized tables
                // before reserving even the first complete rectangle.
                if self.rects_left > MAX_VIDEO_RECTS {
                    return Err(ProtocolError::Serialization(
                        "too many video rectangles".into(),
                    ));
                }
                let r = DirtyRect {
                    x: field.get_u32(),
                    y: field.get_u32(),
                    width: field.get_u32(),
                    height: field.get_u32(),
                    data_offset: field.get_u32(),
                    data_len: field.get_u32(),
                };
                if frame.codec.is_annex_b() {
                    return Err(ProtocolError::Serialization(
                        "annex-b video frame must not carry rectangles".into(),
                    ));
                }
                check_rect(&r, frame.width, frame.height, self.bytes_left)?;
                self.decoded_bytes = self
                    .decoded_bytes
                    .checked_add(bgra_bytes(r.width, r.height)?)
                    .filter(|&bytes| bytes <= self.canvas_budget)
                    .ok_or_else(|| {
                        ProtocolError::Serialization(
                            "decoded rectangles exceed canvas budget".into(),
                        )
                    })?;
                if !self.discarded {
                    let result = append_received(&mut frame.rects, &[r], self.rects_left);
                    self.settle_append(result);
                }
                self.rects_left -= 1;
            } else {
                let (frame, count, data_len) = parse_header(field, self.total, self.allow_hevc)?;
                self.canvas_budget = if frame.codec.is_annex_b() {
                    0
                } else {
                    bgra_bytes(frame.width, frame.height)?
                };
                self.rects_left = count;
                self.bytes_left = data_len;
                self.frame = Some(frame);
            }
        }
        Ok(())
    }

    pub(super) fn finish(
        self,
        dropped: &mut Option<EncodedFrame>,
    ) -> Result<EncodedFrame, ProtocolError> {
        if self.rects_left != 0 || self.bytes_left != 0 || self.used != 0 {
            return Err(ProtocolError::TruncatedFrame);
        }
        let frame = self.frame.ok_or(ProtocolError::TruncatedFrame)?;
        if self.discarded {
            *dropped = Some(frame);
            return Err(ProtocolError::Serialization(VIDEO_ALLOCATION_FAILED.into()));
        }
        Ok(frame)
    }
}

fn parse_header(
    mut input: &[u8],
    total: usize,
    allow_hevc: bool,
) -> Result<(EncodedFrame, usize, usize), ProtocolError> {
    let sequence = input.get_u64();
    let monitor_id = input.get_u32();
    let width = input.get_u32();
    let height = input.get_u32();
    if !(1..=MAX_VIDEO_DIM).contains(&width) || !(1..=MAX_VIDEO_DIM).contains(&height) {
        return Err(ProtocolError::Serialization(
            "invalid video dimensions".into(),
        ));
    }
    let timestamp_ms = input.get_u64();
    let codec = VideoCodec::from_wire_code(input.get_u8())
        .ok_or_else(|| ProtocolError::Serialization("invalid video codec".into()))?;
    validate_video_codec_negotiated(codec, allow_hevc)?;
    let is_keyframe = match input.get_u8() {
        0 => false,
        1 => true,
        _ => return Err(ProtocolError::Serialization("invalid keyframe flag".into())),
    };
    let count = input.get_u32() as usize;
    if codec.is_annex_b() && count != 0 {
        return Err(ProtocolError::Serialization(
            "annex-b video frame must not carry rectangles".into(),
        ));
    }
    if count > (total - VIDEO_HEADER) / RECT_SIZE {
        return Err(ProtocolError::TruncatedFrame);
    }
    let data_len = total - VIDEO_HEADER - count * RECT_SIZE;
    Ok((
        EncodedFrame {
            sequence,
            monitor_id,
            width,
            height,
            timestamp_ms,
            codec,
            is_keyframe,
            rects: Vec::new(),
            payload: Vec::new(),
        },
        count,
        data_len,
    ))
}

#[cfg(test)]
mod video_tests {
    use super::*;

    fn pixel() -> EncodedFrame {
        EncodedFrame {
            sequence: 1,
            monitor_id: 2,
            width: 1,
            height: 1,
            timestamp_ms: 3,
            codec: VideoCodec::DirtyRectBgraRaw,
            is_keyframe: true,
            rects: vec![DirtyRect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
                data_offset: 0,
                data_len: 4,
            }],
            payload: vec![4, 5, 6, 7],
        }
    }

    #[test]
    fn v1_video_bytes_and_fallible_allocation() {
        let frame = pixel();
        let payload = [
            0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 3, 1,
            1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 4,
            4, 5, 6, 7,
        ];
        assert_eq!(encode_video_payload(&frame).unwrap(), payload);
        let wire = encode_encoded_frame(&frame).unwrap();
        assert_eq!(&wire[..12], b"TNDK\x00\x01\x02\x00\x00\x00\x00\x3e");
        assert_eq!(&wire[12..], payload);
        assert!(!encode_video(&frame, 62, usize::MAX)
            .unwrap_err()
            .is_video_allocation_failure());
        assert!(encode_video(&frame, 62, isize::MAX as usize)
            .unwrap_err()
            .is_video_allocation_failure());
    }

    #[test]
    fn rectangle_count_is_capped_before_table_allocation() {
        let mut frame = pixel();
        frame.width = 256;
        frame.height = 257;
        frame.rects.resize(MAX_VIDEO_RECTS, frame.rects[0]);
        let bytes = encode_video_payload(&frame).unwrap();
        assert_eq!(decode_video_payload(&bytes).unwrap(), frame);
        frame.rects.push(frame.rects[0]);
        let bytes = encode_video_payload(&frame).unwrap();
        let mut decoder = VideoDecoder::new(bytes.len(), false).unwrap();
        assert!(decoder.append(&bytes[..VIDEO_HEADER + RECT_SIZE]).is_err());
        assert_eq!(decoder.capacities(), (0, 0));
    }

    #[test]
    fn shared_tile_data_counts_once_per_decoded_rectangle_across_chunks() {
        for codec in [VideoCodec::DirtyRectBgraRaw, VideoCodec::DirtyRectBgraZlib] {
            let mut frame = pixel();
            frame.codec = codec;
            frame.width = 2;
            frame.rects.push(frame.rects[0]);
            let mut bytes = encode_video_payload(&frame).unwrap();
            assert_eq!(decode_video_payload(&bytes).unwrap(), frame);
            bytes[15] = 1;
            let mut decoder = VideoDecoder::new(bytes.len(), false).unwrap();
            let split = VIDEO_HEADER + RECT_SIZE + 1;
            decoder.append(&bytes[..split]).unwrap();
            assert!(decoder.append(&bytes[split..]).is_err());
            assert_eq!(decoder.capacities().1, 0);
        }
    }

    #[test]
    fn full_screen_4k_and_compressed_8k_fit_one_canvas() {
        // The protocol treats compressed data as opaque. Only the decoded
        // rectangle size, not its wire length, should consume the canvas.
        for (width, height) in [(3840, 2160), (7680, 4320)] {
            let mut frame = pixel();
            frame.codec = VideoCodec::DirtyRectBgraZlib;
            frame.width = width;
            frame.height = height;
            frame.rects[0].width = width;
            frame.rects[0].height = height;
            let bytes = encode_video_payload(&frame).unwrap();
            assert_eq!(decode_video_payload(&bytes).unwrap(), frame);
            frame.rects.push(frame.rects[0]);
            assert!(decode_video_payload(&encode_video_payload(&frame).unwrap()).is_err());
        }
    }

    #[test]
    fn invalid_dimensions_and_overflowing_ranges_are_rejected() {
        let mut frame = pixel();
        frame.width = MAX_VIDEO_DIM;
        frame.height = MAX_VIDEO_DIM;
        let bytes = encode_video_payload(&frame).unwrap();
        assert_eq!(decode_video_payload(&bytes).unwrap(), frame);
        for (offset, value) in [
            (12, 0),
            (16, 0),
            (12, MAX_VIDEO_DIM + 1),
            (16, MAX_VIDEO_DIM + 1),
            (34, u32::MAX),
            (38, u32::MAX),
            (42, 0),
            (46, 0),
            (50, u32::MAX),
        ] {
            let mut bad = bytes.clone();
            bad[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
            assert!(decode_video_payload(&bad).is_err());
        }
    }

    #[test]
    fn annex_b_frames_reject_rectangles_without_allocating() {
        for (codec, allow_hevc) in [
            (VideoCodec::H264AnnexB, false),
            (VideoCodec::HevcAnnexB, true),
        ] {
            let mut frame = pixel();
            frame.codec = codec;
            assert!(encode_video_payload(&frame).is_err());

            // Wire payload carrying a valid-looking rect table with Annex-B codec must fail
            // in parse_header before any rectangle buffer is allocated.
            let mut raw = pixel();
            raw.codec = VideoCodec::DirtyRectBgraRaw;
            let mut wire = encode_video_payload(&raw).unwrap();
            wire[28] = codec.wire_code();
            let mut decoder = VideoDecoder::new(wire.len(), allow_hevc).unwrap();
            assert!(decoder.append(&wire[..VIDEO_HEADER]).is_err());
            assert!(decoder.header().is_none());
            assert!(decode_video_payload_negotiated(&wire, allow_hevc).is_err());

            // Even a huge rect_count claim must fail immediately at header parse.
            let mut huge = wire.clone();
            huge[30..34].copy_from_slice(&(MAX_VIDEO_RECTS as u32).to_be_bytes());
            assert!(decode_video_payload_negotiated(&huge, allow_hevc).is_err());
        }
    }
}

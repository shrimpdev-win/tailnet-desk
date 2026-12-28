use super::{
    codec::{check_len, header, split},
    FrameKind, ProtocolError, FRAME_HEADER_LEN, MAX_FILE_TRANSFER_BYTES,
};
use bytes::{Buf, BufMut};

/// The sender normally uses FILE_CHUNK_SIZE. Receivers allow up to twice that.
pub const MAX_FILE_CHUNK_BYTES: usize = 256 * 1024;
const OFFSET_LEN: usize = 8;

/// These host actions depend on transfer support and live desktop state.
pub fn restrict_file_extensions(base: &[String], extra: &mut Vec<String>) {
    if !base.iter().any(|e| e == crate::EXT_FILE_TRANSFER)
        || !base.iter().any(|e| e == crate::EXT_DESKTOP_STATE)
    {
        extra.retain(|e| {
            e != crate::EXT_HOST_FILE_PICKER
                && e != crate::EXT_REMOTE_FILE_REVEAL
                && e != crate::EXT_REMOTE_FILE_HANDOFF
        });
    }
}

/// Safe, stable values for the existing FileAccept/FileComplete reason field.
/// Never pass arbitrary peer text, local paths or OS details to the other side.
/// What a host answers to `RequestClipboard` when it sends no content. Released
/// viewers show these as a refused operation. Older hosts do not answer at all.
pub mod clipboard_answer {
    use crate::{ErrorCode, WireMessage};

    pub const NOTHING: &str = "Clipboard has nothing to share";
    pub const BUSY: &str = "Clipboard busy";
    pub const REFUSED: &str = "Clipboard unavailable";

    pub fn message(answer: &str) -> WireMessage {
        WireMessage::Error {
            code: match answer {
                NOTHING => ErrorCode::Internal,
                BUSY => ErrorCode::RateLimited,
                _ => ErrorCode::DesktopAccessDenied,
            },
            message: answer.into(),
        }
    }
}

pub mod transfer_reason {
    pub const BUSY: &str = "File transfer busy";
    pub const DESKTOP: &str = "File receive requires control";
    pub const USER: &str = "File receive user unavailable";
    pub const DESTINATION: &str = "Download unavailable";
    pub const METADATA: &str = "Invalid file offer metadata";
    pub const VERIFY: &str = "Remote file verification failed";
    pub const WRITE: &str = "Download failed";
    pub const DECLINED: &str = "File offer declined";

    pub const UNKNOWN: &str = "Unknown transfer";
    pub const RATE_LIMITED: &str = "Too many folder open requests";
    pub const OPEN_FAILED: &str = "Cannot open transfer folder";

    pub fn reveal_from_wire(reason: Option<&str>) -> &'static str {
        [
            DESKTOP,
            USER,
            BUSY,
            DESTINATION,
            UNKNOWN,
            RATE_LIMITED,
            OPEN_FAILED,
        ]
        .into_iter()
        .find(|code| Some(*code) == reason)
        .unwrap_or(OPEN_FAILED)
    }

    pub fn reveal_from_local(error: &str) -> &'static str {
        match error {
            "Non-elevated console user unavailable" | "Console user impersonation unavailable" => {
                USER
            }
            "Transfer permission revoked"
            | "File transfer is unavailable"
            | "Receive not permitted"
            | "Receive cancelled" => DESKTOP,
            "Unsafe file name" | "Cannot open destination directory" => DESTINATION,
            _ => reveal_from_wire(Some(error)),
        }
    }

    pub const FILE_MISSING: &str = "Received file no longer exists";
    pub const COPY_FAILED: &str = "Cannot copy the remote path";
    pub const NOT_DROPPED: &str = "Nothing here accepts the file";
    pub const DROP_FAILED: &str = "Cannot drop the file";

    pub fn hand_off_from_wire(reason: Option<&str>) -> &'static str {
        [
            DESKTOP,
            USER,
            BUSY,
            DESTINATION,
            UNKNOWN,
            RATE_LIMITED,
            FILE_MISSING,
            COPY_FAILED,
            NOT_DROPPED,
        ]
        .into_iter()
        .find(|code| Some(*code) == reason)
        .unwrap_or(DROP_FAILED)
    }

    pub fn from_wire(reason: Option<&str>, accepted: bool) -> &'static str {
        [BUSY, DESKTOP, USER, DESTINATION, METADATA, VERIFY, WRITE]
            .into_iter()
            .find(|code| Some(*code) == reason)
            .unwrap_or(if accepted { WRITE } else { DECLINED })
    }

    pub fn from_local(error: &str, accepted: bool) -> &'static str {
        match error {
            BUSY => BUSY,
            "Non-elevated console user unavailable" | "Console user impersonation unavailable" => {
                USER
            }
            "Transfer permission revoked"
            | "File transfer is unavailable"
            | "Receive not permitted"
            | "Receive cancelled" => DESKTOP,
            "Invalid transfer offer" | METADATA | "Unsafe file name" | "File too large" => METADATA,
            "File size or SHA-256 mismatch" => VERIFY,
            _ if accepted => WRITE,
            _ => DESTINATION,
        }
    }

    /// Validate a strictly bounded, non-PII diagnostic stage code of the form
    /// `<stage>:<win32>` (`[a-z_]{1,32}:[0-9]{1,10}`). Never pass arbitrary
    /// peer text, paths, or OS error strings across the wire or into the UI.
    pub fn sanitize_diag(raw: Option<&str>) -> Option<String> {
        let code = raw?;
        let (stage, num) = code.split_once(':')?;
        if stage.is_empty()
            || stage.len() > 32
            || !stage.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
            || num.is_empty()
            || num.len() > 10
            || !num.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        Some(code.to_owned())
    }

    #[test]
    fn remote_errors_are_allowlisted_and_legacy_reasons_are_generic() {
        for code in [BUSY, DESKTOP, USER, DESTINATION, METADATA, VERIFY, WRITE] {
            assert_eq!(from_wire(Some(code), false), code);
        }
        for raw in [
            None,
            Some("File offer refused"),
            Some("Download failed at C:\\private"),
        ] {
            assert_eq!(from_wire(raw, false), DECLINED);
            assert_eq!(from_wire(raw, true), WRITE);
        }
        assert_eq!(
            from_local("Non-elevated console user unavailable", false),
            USER
        );
        assert_eq!(
            from_local("Cannot open destination directory", false),
            DESTINATION
        );
        assert_eq!(from_local("File transfer is unavailable", false), DESKTOP);
        assert_eq!(from_local("File size or SHA-256 mismatch", true), VERIFY);
    }

    #[test]
    fn diagnostic_stage_codes_are_strictly_bounded_and_sanitized() {
        assert_eq!(
            sanitize_diag(Some("admin_membership:5")).as_deref(),
            Some("admin_membership:5")
        );
        assert_eq!(sanitize_diag(Some("a:0")).as_deref(), Some("a:0"));
        let max_valid = format!("{}:{}", "a".repeat(32), "9".repeat(10));
        assert_eq!(
            sanitize_diag(Some(&max_valid)).as_deref(),
            Some(max_valid.as_str())
        );
        let stage_too_long = format!("{}:5", "a".repeat(33));
        let num_too_long = format!("stage:{}", "9".repeat(11));
        for bad in [
            "",
            "admin_membership",
            ":5",
            "admin_membership:",
            "Admin_membership:5",
            "admin-membership:5",
            "stage1:5",
            "admin_membership:5:6",
            "admin_membership:-5",
            "admin_membership:0x5",
            r"C:\Users\alice:5",
            "admin_membership:5\n",
            &stage_too_long,
            &num_too_long,
        ] {
            assert_eq!(sanitize_diag(Some(bad)), None, "should reject {bad:?}");
        }
        assert_eq!(sanitize_diag(None), None);
    }
}

/// Accept one Windows file component unchanged. Never strip a path prefix,
/// rewrite an invalid name, or silently choose a different destination.
pub fn sanitize_transfer_filename(raw: &str) -> Result<String, ProtocolError> {
    let invalid = || ProtocolError::Serialization("invalid transfer filename".into());
    if raw.trim().is_empty()
        || raw.chars().take(201).count() > 200
        || raw.encode_utf16().count() > 255
        || raw.contains("..")
        || raw.ends_with(['.', ' '])
        || raw.chars().any(|c| {
            c.is_control()
                || matches!(c,
            '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*' |
            '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
    {
        return Err(invalid());
    }

    // Windows also recognizes superscript 1, 2 and 3 in DOS device names.
    let stem = raw
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    let port = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"));
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || port.is_some_and(|n| {
        matches!(
            n,
            "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
        )
    }) {
        return Err(invalid());
    }
    Ok(raw.to_owned())
}

fn check_chunk(offset: u64, len: usize) -> Result<(), ProtocolError> {
    check_len(len, MAX_FILE_CHUNK_BYTES)?;
    if len == 0
        || offset
            .checked_add(len as u64)
            .is_none_or(|end| end > MAX_FILE_TRANSFER_BYTES)
    {
        return Err(ProtocolError::Serialization(
            "invalid file chunk extent".into(),
        ));
    }
    Ok(())
}

/// An empty file needs no data messages. Stream association and the expected
/// offset belong to the authenticated transfer state, not this frame codec.
pub fn encode_file_chunk(offset: u64, data: &[u8]) -> Result<Vec<u8>, ProtocolError> {
    check_chunk(offset, data.len())?;
    let mut wire = Vec::with_capacity(FRAME_HEADER_LEN + OFFSET_LEN + data.len());
    wire.resize(FRAME_HEADER_LEN, 0);
    wire.put_u64(offset);
    wire.extend_from_slice(data);
    header(&mut wire, FrameKind::FileData);
    Ok(wire)
}

/// Zero-copy counterpart to [`decode_file_chunk`], borrowing the payload slice from `wire_bytes`.
pub fn decode_file_chunk_ref(wire_bytes: &[u8]) -> Result<(u64, &[u8], usize), ProtocolError> {
    let (h, mut body) = split(wire_bytes)?;
    if h.kind != FrameKind::FileData {
        return Err(ProtocolError::InvalidFrameKind(h.kind as u8));
    }
    if body.len() < OFFSET_LEN {
        return Err(ProtocolError::TruncatedFrame);
    }
    let offset = body.get_u64();
    check_chunk(offset, body.len())?;
    Ok((offset, body, FRAME_HEADER_LEN + OFFSET_LEN + body.len()))
}

pub fn decode_file_chunk(wire_bytes: &[u8]) -> Result<(u64, Vec<u8>, usize), ProtocolError> {
    let (offset, body, consumed) = decode_file_chunk_ref(wire_bytes)?;
    Ok((offset, body.to_vec(), consumed))
}

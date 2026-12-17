use super::{
    codec::{check_len, header, split},
    FrameKind, ProtocolError, FRAME_HEADER_LEN, MAX_FILE_TRANSFER_BYTES,
};
use bytes::{Buf, BufMut};

/// The sender normally uses FILE_CHUNK_SIZE. Receivers allow up to twice that.
pub const MAX_FILE_CHUNK_BYTES: usize = 256 * 1024;
const OFFSET_LEN: usize = 8;

/// Safe, stable values for the existing FileAccept/FileComplete reason field.
/// Never pass arbitrary peer text, local paths or OS details to the other side.
pub mod transfer_reason {
    pub const BUSY: &str = "File transfer busy";
    pub const DESKTOP: &str = "File receive requires control";
    pub const USER: &str = "File receive user unavailable";
    pub const DESTINATION: &str = "Download unavailable";
    pub const METADATA: &str = "Invalid file offer metadata";
    pub const VERIFY: &str = "Remote file verification failed";
    pub const WRITE: &str = "Download failed";
    pub const DECLINED: &str = "File offer declined";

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

pub fn decode_file_chunk(wire_bytes: &[u8]) -> Result<(u64, Vec<u8>, usize), ProtocolError> {
    let (h, mut body) = split(wire_bytes)?;
    if h.kind != FrameKind::FileData {
        return Err(ProtocolError::InvalidFrameKind(h.kind as u8));
    }
    if body.len() < OFFSET_LEN {
        return Err(ProtocolError::TruncatedFrame);
    }
    let offset = body.get_u64();
    check_chunk(offset, body.len())?;
    Ok((
        offset,
        body.to_vec(),
        FRAME_HEADER_LEN + OFFSET_LEN + body.len(),
    ))
}

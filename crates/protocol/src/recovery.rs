//! Stable transport identifiers used by both hosts. These are not translated
//! UI copy. Never classify untrusted disconnect text as a local I/O failure.

pub const CONNECTION_CLOSED: &str = "Connection closed";
pub const TRUNCATED_FRAME: &str = "Truncated frame";
pub const SEND_FAILED: &str = "Send failed";
pub const SEND_TIMEOUT: &str = "Send timeout";
pub const HEARTBEAT_LOST: &str = "Heartbeat lost";
pub const PEER_UNAVAILABLE: &str = "Peer verification unavailable";
pub const FRAME_TIMEOUT: &str = "Frame timeout";
/// Also sent when a screen cannot be encoded. Older viewers know this value.
pub const PICTURE_STALLED: &str = "Frame send failed";

/// A retry still requires a valid session, binding and current authorization.
/// The viewer separately handles host restart and monitor subscription timeout.
pub fn is_transient_error(reason: &str) -> bool {
    matches!(
        reason,
        CONNECTION_CLOSED
            | TRUNCATED_FRAME
            | SEND_FAILED
            | SEND_TIMEOUT
            | HEARTBEAT_LOST
            | PEER_UNAVAILABLE
            | FRAME_TIMEOUT
            | PICTURE_STALLED
    )
}

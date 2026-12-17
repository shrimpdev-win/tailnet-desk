//! After authentication, a host can grant a short-lived reference to one window.
//! Neither a native window handle nor a desktop coordinate crosses the wire.
use serde::{Deserialize, Serialize};
use std::fmt;

pub const EXT_MOVE_WINDOW: &str = "moveWindow";
pub const WINDOW_TITLE_LIMIT: usize = 256;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WindowMoveRequest {
    pub request_id: u64,
    pub epoch: u64,
    pub operation: WindowMoveOperation,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum WindowMoveOperation {
    Inspect {
        source_id: u32,
    },
    Move {
        source_id: u32,
        destination_id: u32,
        token: String,
    },
    Undo {
        source_id: u32,
        token: String,
    },
    // A status query uses the original request ID. It can never start an operation.
    Status {
        source_id: u32,
    },
}

impl WindowMoveOperation {
    pub fn source(&self) -> u32 {
        match self {
            Self::Inspect { source_id }
            | Self::Move { source_id, .. }
            | Self::Undo { source_id, .. }
            | Self::Status { source_id } => *source_id,
        }
    }
}

impl WindowMoveRequest {
    pub fn valid(&self) -> bool {
        self.request_id != 0
            && match &self.operation {
                WindowMoveOperation::Move {
                    source_id,
                    destination_id,
                    token,
                } => source_id != destination_id && valid_token(token),
                WindowMoveOperation::Undo { token, .. } => valid_token(token),
                _ => true,
            }
    }
}

fn valid_token(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn window_title_char(ch: char) -> bool {
    !ch.is_control()
        && !matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' |
        '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WindowMoveCode {
    Ready,
    Moved,
    Undone,
    NoWindow,
    WrongMonitor,
    Protected,
    Changed,
    Unavailable,
    Failed,
    Expired,
    Forbidden,
    Busy,
    Unknown,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WindowMoveResult {
    pub request_id: u64,
    pub code: WindowMoveCode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

impl WindowMoveResult {
    pub fn new(request_id: u64, code: WindowMoveCode) -> Self {
        Self {
            request_id,
            code,
            token: None,
            title: None,
        }
    }

    pub fn valid(&self) -> bool {
        self.request_id != 0
            && match self.code {
                WindowMoveCode::Ready => {
                    self.token.as_deref().is_some_and(valid_token)
                        && self.title.as_deref().is_some_and(|title| {
                            title.len() <= WINDOW_TITLE_LIMIT * 4
                                && title.chars().count() <= WINDOW_TITLE_LIMIT
                                && title.chars().all(window_title_char)
                        })
                }
                WindowMoveCode::Moved => {
                    self.token.as_deref().is_some_and(valid_token) && self.title.is_none()
                }
                _ => self.token.is_none() && self.title.is_none(),
            }
    }
}

impl fmt::Debug for WindowMoveRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WindowMoveRequest")
            .field("request_id", &self.request_id)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for WindowMoveResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WindowMoveResult")
            .field("request_id", &self.request_id)
            .field("code", &self.code)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        decode_pre_auth_wire_message, decode_wire_message, encode_wire_message, WireMessage,
    };

    #[test]
    fn wire_roundtrip_is_post_auth_only_and_never_logs_window_data() {
        let token = "ab".repeat(16);
        let messages = [
            WireMessage::WindowMove {
                request: WindowMoveRequest {
                    request_id: 42,
                    epoch: 5,
                    operation: WindowMoveOperation::Move {
                        source_id: 0,
                        destination_id: 7,
                        token: token.clone(),
                    },
                },
            },
            WireMessage::WindowMoveResult {
                result: WindowMoveResult {
                    request_id: 41,
                    code: WindowMoveCode::Ready,
                    title: Some("Private title".into()),
                    token: Some(token.clone()),
                },
            },
        ];
        for message in messages {
            let frame = encode_wire_message(&message).unwrap();
            assert!(decode_pre_auth_wire_message(&frame).is_err());
            assert_eq!(decode_wire_message(&frame).unwrap().0, message);
            let debug = format!("{message:?}");
            assert!(!debug.contains(&token));
            assert!(!debug.contains("Private title"));
        }
        let bad = WireMessage::WindowMoveResult {
            result: WindowMoveResult::new(15, WindowMoveCode::Ready),
        };
        assert!(encode_wire_message(&bad).is_err());
    }

    #[test]
    fn operations_are_bounded_and_do_not_accept_handles() {
        let mut request = WindowMoveRequest {
            request_id: 1,
            epoch: 0,
            operation: WindowMoveOperation::Move {
                source_id: 0,
                destination_id: 1,
                token: "f".repeat(32),
            },
        };
        assert!(request.valid());
        assert!(!format!("{request:?}").contains(&"f".repeat(32)));
        request.request_id = 0;
        assert!(!request.valid());
        request.request_id = 2;
        for token in ["q".repeat(32), "f".repeat(31), "f".repeat(33)] {
            request.operation = WindowMoveOperation::Undo {
                source_id: 0,
                token,
            };
            assert!(!request.valid());
        }
        request.operation = WindowMoveOperation::Move {
            source_id: 0,
            destination_id: 0,
            token: "0".repeat(32),
        };
        assert!(!request.valid());
        assert!(serde_json::from_str::<WindowMoveOperation>(
            r#"{"kind":"inspect","sourceId":0,"hwnd":5}"#
        )
        .is_err());
    }

    #[test]
    fn only_a_successful_inspection_can_return_a_bounded_title() {
        let mut reply = WindowMoveResult::new(1, WindowMoveCode::Ready);
        assert!(!reply.valid());
        reply.token = Some("abc1".repeat(8));
        reply.title = Some("가".repeat(WINDOW_TITLE_LIMIT));
        assert!(reply.valid());
        assert!(!format!("{reply:?}").contains("가"));
        for name in [
            "가".repeat(WINDOW_TITLE_LIMIT + 1),
            "x\n".into(),
            "a\u{202e}b".into(),
        ] {
            reply.title = Some(name);
            assert!(!reply.valid());
        }
        reply.title = None;
        reply.code = WindowMoveCode::Moved;
        assert!(reply.valid());
        reply.code = WindowMoveCode::Forbidden;
        assert!(!reply.valid());
        reply.token = None;
        assert!(reply.valid());
    }
}

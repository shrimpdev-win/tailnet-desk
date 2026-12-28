//! One clipboard read over the authenticated picker pipe. Only metadata is serialized.
use super::{console, Checked, START_TIMEOUT, UNAVAILABLE};
use crate::{
    caller, is_running_as_system, live_console, pipe_io,
    worker_ipc::{recv_worker_message, send_worker_message},
};
use serde::{Deserialize, Serialize};
use std::{fs::File, sync::atomic::AtomicBool, time::Instant};
use tailnet_desk_input::{
    clipboard_sequence, ClipboardPayload, InputError, Win32ClipboardBridge,
    MAX_CLIPBOARD_IMAGE_BYTES, MAX_CLIPBOARD_UTF8_BYTES,
};
use windows::Win32::{
    Foundation::HANDLE,
    Storage::FileSystem::{ReadFile, WriteFile},
    System::IO::OVERLAPPED,
};
use zeroize::Zeroizing;

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    pub(super) sequence: u32,
    pub(super) allow_images: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum Reply {
    Empty { sequence: u32 },
    Busy,
    Denied,
    Text { sequence: u32, len: usize },
    Image { sequence: u32, len: usize },
}

fn unavailable() -> InputError {
    InputError::Clipboard("shared clipboard unavailable".into())
}

impl Reply {
    fn layout(&self, allow_images: bool) -> Result<(u32, usize), InputError> {
        let (sequence, len) = match *self {
            Self::Empty { sequence } => (sequence, 0),
            Self::Busy => return Err(InputError::ClipboardBusy),
            Self::Text {
                sequence,
                len: len @ 1..=MAX_CLIPBOARD_UTF8_BYTES,
            } => (sequence, len),
            Self::Image {
                sequence,
                len: len @ 1..=MAX_CLIPBOARD_IMAGE_BYTES,
            } if allow_images => (sequence, len),
            _ => return Err(unavailable()),
        };
        if sequence == 0 {
            return Err(unavailable());
        }
        Ok((sequence, len))
    }
}

fn sensitive_bytes(payload: ClipboardPayload) -> Zeroizing<Vec<u8>> {
    Zeroizing::new(match payload {
        ClipboardPayload::Text(text) => text.into_bytes(),
        ClipboardPayload::Image(image) => image.png_bytes,
    })
}

// One write and one matching read, even when larger than the pipe's buffer. A short
// completion or ERROR_MORE_DATA is not a continuation. Cancellation can race completion.
fn transfer(
    pipe: &File,
    len: usize,
    allowed: &dyn Fn() -> bool,
    start: impl FnOnce(HANDLE, *mut OVERLAPPED) -> windows::core::Result<()>,
) -> Checked<()> {
    if !allowed() {
        return Err(UNAVAILABLE);
    }
    let mut cancelled = false;
    let count = pipe_io::overlapped_io(
        pipe,
        || {
            cancelled = !allowed();
            cancelled
        },
        None,
        start,
    )
    .map_err(|_| UNAVAILABLE)?;
    if cancelled || count as usize != len || !allowed() {
        return Err(UNAVAILABLE);
    }
    Ok(())
}

fn header(pipe: &File, reply: Reply) -> Checked<()> {
    send_worker_message(pipe, &AtomicBool::new(false), &reply, START_TIMEOUT)
        .map_err(|_| UNAVAILABLE)
}

fn write_body(pipe: &File, bytes: &[u8], allowed: &dyn Fn() -> bool) -> Checked<()> {
    transfer(pipe, bytes.len(), allowed, |h, ov| {
        // SAFETY: The slice stays live until overlapped_io drains the write.
        unsafe { WriteFile(h, Some(bytes), None, Some(ov)) }
    })
}

pub(super) fn serve(pipe: &File, session: u32) -> Checked<()> {
    let request: Request = recv_worker_message(pipe, &AtomicBool::new(false), Some(START_TIMEOUT))
        .map_err(|_| UNAVAILABLE)?;
    // The duplex client has consumed the sole request. Peeking its read end
    // now checks that the host still holds the other end, not for more data.
    let active = || console(session) && live_console(session) && caller::client_waits(pipe);
    if request.sequence == 0 || is_running_as_system() || !active() {
        return header(pipe, Reply::Denied);
    }
    match clipboard_sequence() {
        0 => return header(pipe, Reply::Denied),
        current if current != request.sequence => return header(pipe, Reply::Busy),
        _ => {}
    }
    let bridge = Win32ClipboardBridge::new();
    let (payload, sequence) = match bridge.read_shared_at(request.sequence, request.allow_images) {
        Ok(value) => value,
        Err(InputError::ClipboardBusy) if active() => return header(pipe, Reply::Busy),
        Err(_) => return header(pipe, Reply::Denied),
    };
    let reply = match &payload {
        None => Reply::Empty { sequence },
        Some(ClipboardPayload::Text(text)) => Reply::Text {
            sequence,
            len: text.len(),
        },
        Some(ClipboardPayload::Image(image)) => Reply::Image {
            sequence,
            len: image.png_bytes.len(),
        },
    };
    let bytes = payload.map(sensitive_bytes);
    // A delayed renderer can advance the sequence while the clipboard is open.
    let current = || active() && clipboard_sequence() == sequence;
    if reply.layout(request.allow_images).is_err() || !current() {
        return header(pipe, Reply::Denied);
    }
    let deadline = Instant::now() + START_TIMEOUT;
    header(pipe, reply)?;
    if let Some(bytes) = bytes {
        write_body(pipe, &bytes, &|| current() && Instant::now() < deadline)?;
    }
    Ok(())
}

pub(super) fn receive(
    pipe: &File,
    request: Request,
    allowed: &dyn Fn() -> bool,
) -> Result<(Option<ClipboardPayload>, u32), InputError> {
    let deadline = Instant::now() + START_TIMEOUT;
    let permitted = || allowed() && Instant::now() < deadline;
    if request.sequence == 0 || !permitted() {
        return Err(unavailable());
    }
    let reply: Reply = pipe_io::read_message(
        pipe,
        || !permitted(),
        None,
        "invalid clipboard reply",
        "trailing clipboard reply data",
    )
    .map_err(|_| unavailable())?;
    if !permitted() {
        return Err(unavailable());
    }
    let (sequence, len) = reply.layout(request.allow_images)?;
    if len == 0 {
        return Ok((None, sequence));
    }
    let mut bytes = Zeroizing::new(vec![0; len]);
    transfer(pipe, len, &permitted, |h, ov| {
        // SAFETY: The allocation stays live and exclusively borrowed through completion.
        unsafe { ReadFile(h, Some(&mut bytes), None, Some(ov)) }
    })
    .map_err(|_| unavailable())?;
    let bytes = std::mem::take(&mut *bytes);
    let payload = if matches!(reply, Reply::Text { .. }) {
        ClipboardPayload::from_shared_text(bytes)
    } else {
        ClipboardPayload::from_shared_png(bytes)
    }
    .map_err(|_| unavailable())?;
    if !permitted() {
        drop(sensitive_bytes(payload));
        return Err(unavailable());
    }
    Ok((Some(payload), sequence))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker_ipc::{accept_worker_pipe, connect_worker_pipe, create_worker_pipe};

    const REQUEST: Request = Request {
        sequence: 7,
        allow_images: true,
    };
    const PNG: &[u8] =
        b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x04\0\0\0\xb5\x1c\x0c\x02\
        \0\0\0\x0bIDAT\x78\xda\x63\x64\xf8\x0f\0\x01\x05\x01\x01\x27\x18\xe3\x66\
        \0\0\0\0IEND\xae\x42\x60\x82";

    fn pair() -> (File, File) {
        let name = super::super::pipe_name(&format!("{:032x}", rand::random::<u128>())).unwrap();
        let server = create_worker_pipe(&name, "D:P(A;;GA;;;OW)").unwrap();
        let client = connect_worker_pipe(&name, false, START_TIMEOUT).unwrap();
        accept_worker_pipe(
            &server,
            None,
            Some(std::process::id()),
            &AtomicBool::new(false),
            START_TIMEOUT,
        )
        .unwrap();
        (server, client)
    }

    fn from_child(
        reply: Reply,
        body: &[u8],
    ) -> Result<(Option<ClipboardPayload>, u32), InputError> {
        let (server, client) = pair();
        std::thread::scope(|scope| {
            // Own the client in the writer so it closes immediately after the last write.
            scope.spawn(move || {
                let deadline = Instant::now() + START_TIMEOUT;
                header(&client, reply).unwrap();
                if !body.is_empty() {
                    let active = || caller::client_waits(&client) && Instant::now() < deadline;
                    write_body(&client, body, &active).unwrap();
                }
            });
            receive(&server, REQUEST, &|| true)
        })
    }

    #[test]
    fn delayed_text_larger_than_the_pipe_preserves_its_rendered_sequence() {
        let text = "x".repeat(MAX_CLIPBOARD_UTF8_BYTES);
        let reply = Reply::Text {
            sequence: 8,
            len: text.len(),
        };
        let (payload, sequence) = from_child(reply, text.as_bytes()).unwrap();
        assert_eq!(sequence, 8);
        assert!(matches!(payload, Some(ClipboardPayload::Text(value)) if value == text));
    }

    #[test]
    fn full_size_png_survives_immediate_child_exit() {
        // Insert one private ancillary chunk after IHDR. These four prefix bytes
        // leave the running CRC of paDd at zero, so any zero-filled tail has
        // checksum 0xffffffff. The decoded image is still just one pixel.
        let (ihdr, rest) = PNG.split_at(33);
        let pad = MAX_CLIPBOARD_IMAGE_BYTES - PNG.len() - 12;
        let mut png = Vec::with_capacity(MAX_CLIPBOARD_IMAGE_BYTES);
        png.extend_from_slice(ihdr);
        png.extend_from_slice(&(pad as u32).to_be_bytes());
        png.extend_from_slice(b"paDd\x28\x0e\x5b\x22");
        png.resize(ihdr.len() + 8 + pad, 0);
        png.extend_from_slice(&[0xff; 4]);
        png.extend_from_slice(rest);

        let reply = Reply::Image {
            sequence: 7,
            len: MAX_CLIPBOARD_IMAGE_BYTES,
        };
        assert!(matches!(
            from_child(reply, &png),
            Ok((Some(ClipboardPayload::Image(image)), 7)) if image.png_bytes == png
        ));
    }

    #[test]
    fn only_an_explicit_empty_reply_reports_no_content() {
        assert!(matches!(
            from_child(Reply::Empty { sequence: 7 }, &[]),
            Ok((None, 7))
        ));
        assert!(matches!(
            from_child(Reply::Busy, &[]),
            Err(InputError::ClipboardBusy)
        ));
        let incomplete = Reply::Text {
            sequence: 7,
            len: 1,
        };
        for reply in [Reply::Denied, incomplete] {
            assert!(matches!(
                from_child(reply, &[]),
                Err(InputError::Clipboard(_))
            ));
        }
    }

    #[test]
    fn only_permitted_complete_images_reach_the_host() {
        for (images, bytes, len, accepted) in [
            (true, PNG, PNG.len(), true),
            (false, PNG, PNG.len(), false),
            (true, PNG, PNG.len() + 1, false),
            (true, PNG, PNG.len() - 1, false),
            (true, &PNG[..8], 8, false),
        ] {
            let (server, client) = pair();
            header(&client, Reply::Image { sequence: 7, len }).unwrap();
            write_body(&client, bytes, &|| true).unwrap();
            let request = Request {
                allow_images: images,
                ..REQUEST
            };
            let result = receive(&server, request, &|| true);
            if accepted {
                assert!(matches!(
                    result,
                    Ok((Some(ClipboardPayload::Image(i)), 7)) if i.png_bytes == PNG
                ));
            } else {
                assert!(matches!(result, Err(InputError::Clipboard(_))));
            }
        }
    }

    #[test]
    fn revocation_at_body_completion_discards_even_valid_text() {
        let (server, client) = pair();
        let reply = Reply::Text {
            sequence: 7,
            len: 1,
        };
        header(&client, reply).unwrap();
        write_body(&client, b"x", &|| true).unwrap();
        // Both messages are queued. The grant ends as soon as the body is drained.
        let granted = || {
            use super::super::raw;
            use windows::Win32::System::Pipes::PeekNamedPipe;
            let mut available = 0;
            // SAFETY: The server stays open and the byte count is writable.
            unsafe { PeekNamedPipe(raw(&server), None, 0, None, Some(&mut available), None) }
                .unwrap();
            available != 0
        };
        assert!(matches!(
            receive(&server, REQUEST, &granted),
            Err(InputError::Clipboard(_))
        ));
    }

    #[test]
    fn invalid_sizes_and_sequences_do_not_authorize_a_body() {
        let text = |len| Reply::Text { sequence: 7, len };
        let image = |len| Reply::Image { sequence: 7, len };
        for reply in [
            Reply::Empty { sequence: 0 },
            text(0),
            image(0),
            text(MAX_CLIPBOARD_UTF8_BYTES + 1),
            image(MAX_CLIPBOARD_IMAGE_BYTES + 1),
        ] {
            assert!(matches!(reply.layout(true), Err(InputError::Clipboard(_))));
        }
    }
}

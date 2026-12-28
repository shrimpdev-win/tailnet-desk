//! Shared overlapped Named Pipe I/O helpers with thread-local reusable read
//! buffers and manual-reset events (eliminating per-call 320 KiB allocations
//! and kernel event churn on 1 Hz management IPC).

use super::ServiceError;
use serde::{de::DeserializeOwned, Serialize};
use std::{
    cell::RefCell,
    fmt,
    fs::File,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
};
use tailnet_desk_protocol::{decode_ipc_message, encode_ipc_message, MAX_IPC_MESSAGE_BYTES};
use windows::Win32::{
    Foundation::{
        ERROR_IO_PENDING, ERROR_OPERATION_ABORTED, ERROR_PIPE_CONNECTED, HANDLE, WAIT_OBJECT_0,
        WAIT_TIMEOUT,
    },
    Storage::FileSystem::{ReadFile, WriteFile},
    System::{
        Threading::{CreateEventW, ResetEvent, WaitForSingleObject},
        IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
    },
};
use zeroize::{Zeroize, Zeroizing};

const IPC_READ_BUF_LEN: usize = MAX_IPC_MESSAGE_BYTES + 4;

thread_local! {
    static READ_BUFFER: RefCell<Option<Zeroizing<Vec<u8>>>> = const { RefCell::new(None) };
    static IO_EVENT: RefCell<Option<OwnedHandle>> = const { RefCell::new(None) };
}

fn pipe_error(e: impl fmt::Display) -> ServiceError {
    ServiceError::PipeIo(e.to_string())
}

fn take_event() -> Result<OwnedHandle, ServiceError> {
    if let Some(owned) = IO_EVENT.with_borrow_mut(Option::take) {
        return Ok(owned);
    }
    // SAFETY: Private unnamed manual-reset event with a single owner.
    Ok(unsafe { OwnedHandle::from_raw_handle(CreateEventW(None, true, false, None)?.0) })
}

fn recycle_event(owned: OwnedHandle) {
    // SAFETY: Caller has drained kernel ownership of `OVERLAPPED` before recycling.
    if unsafe { ResetEvent(HANDLE(owned.as_raw_handle())) }.is_ok() {
        IO_EVENT.with_borrow_mut(|slot| {
            if slot.is_none() {
                *slot = Some(owned);
            }
        });
    }
}

fn take_read_buffer() -> Zeroizing<Vec<u8>> {
    READ_BUFFER
        .with_borrow_mut(Option::take)
        .unwrap_or_else(|| Zeroizing::new(vec![0u8; IPC_READ_BUF_LEN]))
}

fn recycle_read_buffer(mut buf: Zeroizing<Vec<u8>>, written: usize) {
    debug_assert_eq!(buf.len(), IPC_READ_BUF_LEN);
    let used = written.min(buf.len());
    buf[..used].zeroize();
    READ_BUFFER.with_borrow_mut(|slot| {
        if slot.is_none() {
            *slot = Some(buf);
        }
    });
}

/// Pins the `OVERLAPPED` record, event handle, and caller's buffers until kernel
/// completion (including the `CancelIoEx` race where completion may still win).
pub(crate) fn overlapped_io(
    pipe: &File,
    mut should_cancel: impl FnMut() -> bool,
    cancelled_message: Option<&'static str>,
    start: impl FnOnce(HANDLE, *mut OVERLAPPED) -> windows::core::Result<()>,
) -> Result<u32, ServiceError> {
    let handle = HANDLE(pipe.as_raw_handle());
    let owned = take_event()?;
    let event = HANDLE(owned.as_raw_handle());
    let mut ov = OVERLAPPED {
        hEvent: event,
        ..Default::default()
    };
    let mut count = 0u32;
    let mut cancelled = false;
    if let Err(err) = start(handle, &mut ov) {
        if err.code() == ERROR_PIPE_CONNECTED.to_hresult() {
            recycle_event(owned);
            return Ok(0);
        }
        if err.code() != ERROR_IO_PENDING.to_hresult() {
            recycle_event(owned);
            return Err(pipe_error(err));
        }
        loop {
            // SAFETY: `owned` keeps `event` alive until `GetOverlappedResult` completes.
            let state = unsafe { WaitForSingleObject(event, 25) };
            if state == WAIT_OBJECT_0 {
                break;
            }
            if state != WAIT_TIMEOUT || should_cancel() {
                cancelled = true;
                // SAFETY: Cancel only this operation and wait before releasing `ov`/buffers.
                unsafe {
                    let _ = CancelIoEx(handle, Some(&ov));
                }
                // Completion can win the cancellation race. Drain and use its actual byte count.
                break;
            }
        }
    }
    // SAFETY: The operation completed synchronously, its event was signalled, or cancellation
    // was requested and `GetOverlappedResult(..., true)` waits until the kernel releases `ov`.
    let result = unsafe { GetOverlappedResult(handle, &ov, &mut count, true) };
    recycle_event(owned);
    match result {
        Ok(()) => Ok(count),
        Err(err) if cancelled && err.code() == ERROR_OPERATION_ABORTED.to_hresult() => {
            Err(match cancelled_message {
                Some(msg) => pipe_error(msg),
                None => pipe_error(err),
            })
        }
        Err(err) => Err(pipe_error(err)),
    }
}

pub(crate) fn decode_frame<T: DeserializeOwned>(
    bytes: &[u8],
    invalid_message: &'static str,
    trailing_message: &'static str,
) -> Result<T, ServiceError> {
    // Serde diagnostics can include user-controlled strings. Keep them off the log.
    let (value, used) = decode_ipc_message(bytes).map_err(|_| pipe_error(invalid_message))?;
    if used != bytes.len() {
        return Err(pipe_error(trailing_message));
    }
    Ok(value)
}

pub(crate) fn read_message<T: DeserializeOwned>(
    pipe: &File,
    should_cancel: impl FnMut() -> bool,
    cancelled_message: Option<&'static str>,
    invalid_message: &'static str,
    trailing_message: &'static str,
) -> Result<T, ServiceError> {
    let mut buf = take_read_buffer();
    // On read error or cancellation, `buf` drops without returning to the pool
    // so `Zeroizing` wipes the entire allocation.
    let n = overlapped_io(pipe, should_cancel, cancelled_message, |h, ov| {
        // SAFETY: `overlapped_io` waits through completion. `ERROR_MORE_DATA` aborts the message.
        unsafe { ReadFile(h, Some(&mut buf), None, Some(ov)) }
    })? as usize;
    let decoded = decode_frame(&buf[..n], invalid_message, trailing_message);
    recycle_read_buffer(buf, n);
    decoded
}

pub(crate) fn write_message<T: Serialize>(
    pipe: &File,
    should_cancel: impl FnMut() -> bool,
    cancelled_message: Option<&'static str>,
    incomplete_message: &'static str,
    value: &T,
) -> Result<(), ServiceError> {
    let bytes = Zeroizing::new(encode_ipc_message(value)?);
    let n = overlapped_io(pipe, should_cancel, cancelled_message, |h, ov| {
        // SAFETY: `bytes` remains valid until `overlapped_io` completes or cancellation drains.
        unsafe { WriteFile(h, Some(&bytes), None, Some(ov)) }
    })?;
    if n as usize != bytes.len() {
        return Err(pipe_error(incomplete_message));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_buffer_reuses_storage_and_zeroizes_written_prefix() {
        let mut first = take_read_buffer();
        let ptr = first.as_ptr();
        first[..128].fill(0xa5);
        recycle_read_buffer(first, 128);

        let second = take_read_buffer();
        assert_eq!(second.as_ptr(), ptr);
        assert!(second.iter().all(|&b| b == 0));
        recycle_read_buffer(second, 0);
    }

    #[test]
    fn event_handle_reuses_recycled_event_and_isolates_nested_takes() {
        let first = take_event().unwrap();
        let raw_first = first.as_raw_handle() as usize;
        // Nested acquisition while `first` is checked out gets an independent handle.
        let nested = take_event().unwrap();
        let raw_nested = nested.as_raw_handle() as usize;
        assert_ne!(raw_first, raw_nested);

        recycle_event(first);
        let reused = take_event().unwrap();
        assert_eq!(reused.as_raw_handle() as usize, raw_first);
        recycle_event(reused);
        drop(nested);
    }
}

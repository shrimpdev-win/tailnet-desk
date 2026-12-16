use super::{error, Result, MAX_MANAGED};
use std::{
    ffi::c_void,
    fs::OpenOptions,
    io::Write,
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
};

const PIPE: &str = r"\\.\pipe\MTTVirtualDisplayPipe";
const PIPE_NOWAIT: u32 = 1;
const SECURITY_SQOS_PRESENT: u32 = 0x0010_0000;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn WaitNamedPipeW(name: *const u16, timeout_ms: u32) -> i32;
    fn SetNamedPipeHandleState(
        handle: *mut c_void,
        mode: *const u32,
        max_collection: *const u32,
        timeout: *const u32,
    ) -> i32;
}

pub(super) fn available() -> bool {
    let name: Vec<_> = PIPE.encode_utf16().chain([0]).collect();
    // SAFETY: The name is NUL-terminated. Zero would request the server's default wait.
    unsafe { WaitNamedPipeW(name.as_ptr(), 1) != 0 }
}

fn command(count: usize) -> Result<Vec<u8>> {
    if !(1..=MAX_MANAGED).contains(&count) {
        return Err(error("invalid MttVDD display count"));
    }
    Ok(format!("SETDISPLAYCOUNT {count}")
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect())
}

pub(super) fn set_count(count: usize) -> Result<()> {
    let data = command(count)?;
    // Request anonymous impersonation only, even when called by LocalSystem.
    // CreateFile on a busy local pipe fails immediately. File owns the handle.
    let mut pipe = OpenOptions::new()
        .read(true)
        .write(true)
        .security_qos_flags(SECURITY_SQOS_PRESENT)
        .open(PIPE)
        .map_err(|_| error("MttVDD pipe unavailable or busy"))?;
    // SAFETY: The handle and mode live through the call. Never block waiting
    // for the driver to read or acknowledge a command that may restart it.
    if unsafe {
        SetNamedPipeHandleState(
            pipe.as_raw_handle(),
            &PIPE_NOWAIT,
            std::ptr::null(),
            std::ptr::null(),
        )
    } == 0
    {
        return Err(error("MttVDD pipe mode unavailable"));
    }
    write_message(&mut pipe, &data)
}

fn write_message(pipe: &mut impl Write, data: &[u8]) -> Result<()> {
    // Never retry a partial command as a separate message.
    if pipe.write(data).ok() != Some(data.len()) {
        return Err(error("MttVDD pipe command failed"));
    }
    Ok(())
}

#[test]
fn bounded_utf16_command() {
    assert!(command(0).is_err());
    assert!(command(5).is_err());
    assert_eq!(
        command(2).unwrap(),
        b"S\0E\0T\0D\0I\0S\0P\0L\0A\0Y\0C\0O\0U\0N\0T\0 \x002\0"
    );
    let mut buffer = [0; 4];
    assert!(write_message(&mut buffer.as_mut_slice(), &command(2).unwrap()).is_err());
    let mut output = Vec::new();
    write_message(&mut output, &command(4).unwrap()).unwrap();
    assert_eq!(output, command(4).unwrap());
}

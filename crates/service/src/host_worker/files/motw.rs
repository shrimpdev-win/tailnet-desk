//! Handle-relative Mark-of-the-Web (`:Zone.Identifier`) stamping for received files.
//!
//! Writes `[ZoneTransfer]\r\nZoneId=3\r\n` directly onto the open `.part` file handle via
//! `NtCreateFile` before `FileRenameInfo` publication so there is no path re-parse or TOCTOU
//! window and the published file carries MOTW atomically from the moment it appears.
use super::{check_handle_not_reparse, io_win32, FileError};
use std::{
    ffi::c_void,
    fs::File,
    io::Write,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::{null, null_mut},
};
use windows::Win32::{
    Foundation::{ERROR_INVALID_FUNCTION, ERROR_INVALID_NAME, ERROR_NOT_SUPPORTED, HANDLE},
    Storage::FileSystem::{
        GetVolumeInformationByHandleW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_WRITE, FILE_SHARE_DELETE,
    },
};

pub(super) const ZONE_IDENTIFIER_DATA: &[u8] = b"[ZoneTransfer]\r\nZoneId=3\r\n";

/// Volume supports named streams (NTFS, ReFS, etc.).
const FILE_NAMED_STREAMS: u32 = 0x0004_0000;
const OBJ_CASE_INSENSITIVE: u32 = 0x0000_0040;
const FILE_OVERWRITE_IF: u32 = 5;
const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x0000_0020;
const FILE_NON_DIRECTORY_FILE: u32 = 0x0000_0040;
const FILE_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

#[repr(C)]
struct UnicodeString {
    length: u16,
    maximum_length: u16,
    buffer: *mut u16,
}

#[repr(C)]
struct ObjectAttributes {
    length: u32,
    root_directory: HANDLE,
    object_name: *mut UnicodeString,
    attributes: u32,
    security_descriptor: *mut c_void,
    security_quality_of_service: *mut c_void,
}

#[repr(C)]
union IoStatusUnion {
    status: i32,
    pointer: *mut c_void,
}

#[repr(C)]
struct IoStatusBlock {
    status_or_pointer: IoStatusUnion,
    information: usize,
}

#[link(name = "ntdll")]
extern "system" {
    fn NtCreateFile(
        file_handle: *mut HANDLE,
        desired_access: u32,
        object_attributes: *mut ObjectAttributes,
        io_status_block: *mut IoStatusBlock,
        allocation_size: *const i64,
        file_attributes: u32,
        share_access: u32,
        create_disposition: u32,
        create_options: u32,
        ea_buffer: *mut c_void,
        ea_length: u32,
    ) -> i32;

    fn RtlNtStatusToDosError(status: i32) -> u32;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VolumeMotwSupport {
    Supported,
    Unsupported,
    UnknownFallback,
}

fn classify_volume_flags(fs_flags: u32) -> VolumeMotwSupport {
    if fs_flags & FILE_NAMED_STREAMS != 0 {
        VolumeMotwSupport::Supported
    } else {
        VolumeMotwSupport::Unsupported
    }
}

fn is_unsupported_ads_error(win32: u32) -> bool {
    matches!(
        win32,
        x if x == ERROR_INVALID_FUNCTION.0
            || x == ERROR_NOT_SUPPORTED.0
            || x == ERROR_INVALID_NAME.0
    )
}

fn should_degrade_open_error(support: VolumeMotwSupport, win32: u32) -> bool {
    support == VolumeMotwSupport::UnknownFallback && is_unsupported_ads_error(win32)
}

fn query_volume_support(file: &File) -> Result<VolumeMotwSupport, FileError> {
    let mut fs_flags = 0u32;
    // SAFETY: The file handle is open and valid; only the filesystem flags output is requested.
    match unsafe {
        GetVolumeInformationByHandleW(
            HANDLE(file.as_raw_handle()),
            None,
            None,
            None,
            Some(&mut fs_flags),
            None,
        )
    } {
        Ok(()) => Ok(classify_volume_flags(fs_flags)),
        Err(err) => {
            let win32 = crate::helper::console_user::win32_code(Some(&err));
            if win32 == ERROR_INVALID_FUNCTION.0 || win32 == ERROR_NOT_SUPPORTED.0 {
                Ok(VolumeMotwSupport::UnknownFallback)
            } else {
                Err(FileError::stage(
                    "Cannot inspect destination volume",
                    "motw_volume",
                    win32,
                ))
            }
        }
    }
}

/// Stamps `:Zone.Identifier` (`ZoneId=3`) directly relative to the open, verified `file` handle.
///
/// Must be called inside the verified console user's impersonation context (never as SYSTEM),
/// after clearing `FILE_ATTRIBUTE_READONLY` (`partial_files::complete`) and before `FileRenameInfo`.
pub(super) fn write_zone_identifier(file: &File) -> Result<(), FileError> {
    check_handle_not_reparse(file)?;
    let support = query_volume_support(file)?;
    if support == VolumeMotwSupport::Unsupported {
        return Ok(());
    }

    let mut stream_name: Vec<u16> = ":Zone.Identifier".encode_utf16().collect();
    let byte_len = (stream_name.len() * size_of::<u16>()) as u16;
    let mut unicode = UnicodeString {
        length: byte_len,
        maximum_length: byte_len,
        buffer: stream_name.as_mut_ptr(),
    };
    let mut attrs = ObjectAttributes {
        length: size_of::<ObjectAttributes>() as u32,
        root_directory: HANDLE(file.as_raw_handle()),
        object_name: &mut unicode,
        attributes: OBJ_CASE_INSENSITIVE,
        security_descriptor: null_mut(),
        security_quality_of_service: null_mut(),
    };
    let mut io_status = IoStatusBlock {
        status_or_pointer: IoStatusUnion { status: 0 },
        information: 0,
    };
    let mut raw_stream = HANDLE::default();

    // SAFETY: `file`, `stream_name`, `unicode`, `attrs`, and `io_status` remain valid for
    // the synchronous `NtCreateFile` call. Passing `root_directory = file` opens the named
    // stream directly on the pinned file object with no path traversal.
    let status = unsafe {
        NtCreateFile(
            &mut raw_stream,
            FILE_GENERIC_WRITE.0,
            &mut attrs,
            &mut io_status,
            null(),
            FILE_ATTRIBUTE_NORMAL.0,
            FILE_SHARE_DELETE.0,
            FILE_OVERWRITE_IF,
            FILE_NON_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_REPARSE_POINT,
            null_mut(),
            0,
        )
    };
    if status < 0 {
        // SAFETY: Pure NTSTATUS-to-Win32 mapping function.
        let win32 = unsafe { RtlNtStatusToDosError(status) };
        if should_degrade_open_error(support, win32) {
            return Ok(());
        }
        return Err(FileError::stage(
            "Cannot mark received file",
            "motw_open",
            win32,
        ));
    }

    // SAFETY: `NtCreateFile` succeeded and transferred ownership of `raw_stream`.
    let mut stream = File::from(unsafe { OwnedHandle::from_raw_handle(raw_stream.0) });
    stream
        .write_all(ZONE_IDENTIFIER_DATA)
        .map_err(|e| FileError::stage("Cannot mark received file", "motw_write", io_win32(&e)))?;
    stream
        .sync_all()
        .map_err(|e| FileError::stage("Cannot mark received file", "motw_sync", io_win32(&e)))?;
    Ok(())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::partial_files;
    use std::{
        fs::{self, OpenOptions},
        os::windows::{ffi::OsStrExt, fs::OpenOptionsExt},
    };
    use windows::Win32::{
        Foundation::ERROR_ACCESS_DENIED,
        Storage::FileSystem::{DELETE, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES},
    };

    pub(in super::super) fn read_zone_identifier(
        path: &std::path::Path,
    ) -> std::io::Result<Vec<u8>> {
        let mut wide: Vec<u16> = r"\\?\".encode_utf16().collect();
        wide.extend(path.as_os_str().encode_wide());
        wide.extend(":Zone.Identifier".encode_utf16());
        let ads_path = std::ffi::OsString::from(String::from_utf16_lossy(&wide));
        fs::read(ads_path)
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn nt_structures_match_windows_x64_abi() {
        assert_eq!(size_of::<UnicodeString>(), 16);
        assert_eq!(size_of::<ObjectAttributes>(), 48);
        assert_eq!(std::mem::offset_of!(ObjectAttributes, root_directory), 8);
        assert_eq!(std::mem::offset_of!(ObjectAttributes, object_name), 16);
        assert_eq!(std::mem::offset_of!(ObjectAttributes, attributes), 24);
        assert_eq!(size_of::<IoStatusBlock>(), 16);
    }

    #[test]
    fn volume_flag_and_error_policy_never_ignores_access_denied_or_ntfs_failures() {
        assert_eq!(
            classify_volume_flags(FILE_NAMED_STREAMS),
            VolumeMotwSupport::Supported
        );
        assert_eq!(classify_volume_flags(0), VolumeMotwSupport::Unsupported);

        // On NTFS (Supported), NO error may ever be degraded.
        for code in [
            ERROR_INVALID_FUNCTION.0,
            ERROR_NOT_SUPPORTED.0,
            ERROR_INVALID_NAME.0,
            ERROR_ACCESS_DENIED.0,
        ] {
            assert!(!should_degrade_open_error(
                VolumeMotwSupport::Supported,
                code
            ));
        }

        // Only unknown-volume fallback degrades on explicit unsupported-ADS codes, NEVER access denied.
        assert!(should_degrade_open_error(
            VolumeMotwSupport::UnknownFallback,
            ERROR_INVALID_FUNCTION.0
        ));
        assert!(should_degrade_open_error(
            VolumeMotwSupport::UnknownFallback,
            ERROR_NOT_SUPPORTED.0
        ));
        assert!(should_degrade_open_error(
            VolumeMotwSupport::UnknownFallback,
            ERROR_INVALID_NAME.0
        ));
        assert!(!should_degrade_open_error(
            VolumeMotwSupport::UnknownFallback,
            ERROR_ACCESS_DENIED.0
        ));
    }

    #[test]
    fn ntfs_readonly_file_fails_closed_and_completed_exclusive_handle_writes_motw() {
        let dir =
            std::env::temp_dir().join(format!("tnd-svc-motw-{:032x}", rand::random::<u128>()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("sample.part");
        let file = OpenOptions::new()
            .write(true)
            .access_mode(FILE_GENERIC_WRITE.0 | FILE_READ_ATTRIBUTES.0 | DELETE.0)
            .create_new(true)
            .share_mode(0)
            .attributes(partial_files::UNTOUCHED)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(&path)
            .unwrap();

        // While FILE_ATTRIBUTE_READONLY (UNTOUCHED) is still set on NTFS, opening
        // :Zone.Identifier for write returns ERROR_ACCESS_DENIED and must fail closed.
        if query_volume_support(&file).unwrap() == VolumeMotwSupport::Supported {
            let err = write_zone_identifier(&file).unwrap_err();
            assert_eq!(err.diag.as_deref(), Some("motw_open:5"));
        }

        // After partial_files::complete clears READONLY, handle-relative stamping succeeds
        // even while the primary stream remains open with share_mode(0).
        partial_files::complete(&file).unwrap();
        write_zone_identifier(&file).unwrap();
        let support = query_volume_support(&file).unwrap();
        drop(file);

        if support == VolumeMotwSupport::Supported {
            assert_eq!(read_zone_identifier(&path).unwrap(), ZONE_IDENTIFIER_DATA);
        }
        let _ = fs::remove_dir_all(&dir);
    }
}

use super::{ClipboardBridge, InputError};
use sha2::{Digest, Sha256};
use std::{fmt, path::PathBuf, time::Duration};
pub use tailnet_desk_protocol::{
    MAX_CLIPBOARD_IMAGE_BYTES, MAX_CLIPBOARD_IMAGE_DIM, MAX_CLIPBOARD_IMAGE_PIXELS,
};
use windows::{
    core::{w, Error, HRESULT, PCWSTR},
    Win32::{
        Foundation::{GlobalFree, ERROR_ACCESS_DENIED, ERROR_BUSY, HANDLE, HGLOBAL, HWND},
        System::{
            DataExchange::{
                CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
                IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW,
                SetClipboardData,
            },
            Memory::{
                GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE, GMEM_ZEROINIT,
            },
        },
        UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE,
        },
    },
};

mod image;

// Standard winuser.h formats, without pulling in Win32_System_Ole.
const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;
pub const MAX_HDROP_BYTES: usize = 256 * 1024;
pub const MAX_CLIPBOARD_FILE_DROP: usize = tailnet_desk_protocol::MAX_CLIPBOARD_FILES;
const CF_DIBV5: u32 = 17;
pub const MAX_CLIPBOARD_DIB_BYTES: usize = 65 * 1024 * 1024;
pub const MAX_CLIPBOARD_UTF8_BYTES: usize = 1_048_576;
const RETRIES: usize = 5;
const RETRY_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Clone, PartialEq, Eq)]
pub struct ClipboardImageData {
    pub width: u32,
    pub height: u32,
    pub png_bytes: Vec<u8>,
}

impl fmt::Debug for ClipboardImageData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClipboardImageData")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("len", &self.png_bytes.len())
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum ClipboardPayload {
    Text(String),
    Image(ClipboardImageData),
}

impl fmt::Debug for ClipboardPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text(text) => f.debug_struct("Text").field("len", &text.len()).finish(),
            Self::Image(data) => f.debug_tuple("Image").field(data).finish(),
        }
    }
}

/// Hash Windows CRLF as LF for echo suppression. Preserve lone CRs and exact PNG bytes.
pub fn clipboard_digest(payload: &ClipboardPayload) -> [u8; 32] {
    let mut hash = Sha256::new();
    match payload {
        ClipboardPayload::Text(text) => {
            hash.update(b"text\0");
            let mut start = 0;
            for (cr, _) in text.match_indices("\r\n") {
                hash.update(&text.as_bytes()[start..cr]);
                start = cr + 1; // Keep the LF without copying the clipboard into a second buffer.
            }
            hash.update(&text.as_bytes()[start..]);
        }
        ClipboardPayload::Image(data) => {
            hash.update(b"img\0");
            hash.update(data.width.to_be_bytes());
            hash.update(data.height.to_be_bytes());
            hash.update(&data.png_bytes);
        }
    }
    hash.finalize().into()
}

/// Compare for inequality across polls. Zero can indicate a denied window station.
pub fn clipboard_sequence() -> u32 {
    // SAFETY: This query takes no handles or pointers and does not open the clipboard.
    unsafe { GetClipboardSequenceNumber() }
}

fn validate_text(text: &str) -> Result<(), InputError> {
    if text.len() > MAX_CLIPBOARD_UTF8_BYTES || text.contains('\0') {
        return Err(InputError::Clipboard(
            "oversized text or embedded NUL".into(),
        ));
    }
    Ok(())
}

fn decode_text(units: &[u16]) -> Result<String, InputError> {
    let text = String::from_utf16(units).map_err(|e| InputError::Clipboard(e.to_string()))?;
    validate_text(&text)?;
    Ok(text)
}

pub(crate) fn parse_dropfiles(bytes: &[u8]) -> Result<Vec<PathBuf>, InputError> {
    const HEADER: usize = 20;
    let invalid = || InputError::Clipboard("invalid file drop".into());
    if !(HEADER..=MAX_HDROP_BYTES).contains(&bytes.len()) {
        return Err(invalid());
    }
    let offset = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
    let wide = u32::from_le_bytes(bytes[16..HEADER].try_into().unwrap());
    if !(HEADER..=bytes.len()).contains(&offset) {
        return Err(invalid());
    }
    let mut files = Vec::new();
    let mut name = Vec::new();
    // Read byte slices so unaligned offsets and trailing allocation padding
    // are harmless. Never guess the source code page of an ANSI path.
    let stride = if wide == 0 { 1 } else { 2 };
    for chunk in bytes[offset..].chunks_exact(stride) {
        let unit = match chunk {
            [lo, hi] => u16::from_le_bytes([*lo, *hi]),
            [byte] if byte.is_ascii() => u16::from(*byte),
            _ => return Err(invalid()),
        };
        if unit != 0 {
            name.push(unit);
        } else if name.is_empty() {
            return Ok(files);
        } else {
            let path = String::from_utf16(&name).map_err(|_| invalid())?;
            // Limit retained paths, but require the list terminator even
            // when later entries will not be offered to the viewer.
            if files.len() < MAX_CLIPBOARD_FILE_DROP && !path.chars().any(char::is_control) {
                files.push(PathBuf::from(path));
            }
            name.clear();
        }
    }
    Err(invalid())
}

fn retry_open(
    mut attempt: impl FnMut() -> windows::core::Result<()>,
    mut sleep: impl FnMut(Duration),
) -> Result<(), InputError> {
    let mut retries = 0;
    loop {
        match attempt() {
            Ok(()) => return Ok(()),
            Err(e)
                if [ERROR_ACCESS_DENIED, ERROR_BUSY]
                    .iter()
                    .any(|code| e.code() == HRESULT::from_win32(code.0)) =>
            {
                if retries == RETRIES {
                    return Err(InputError::ClipboardBusy);
                }
                retries += 1;
                sleep(RETRY_INTERVAL);
            }
            Err(e) => return Err(clipboard_error(e)),
        }
    }
}

fn clipboard_error(error: Error) -> InputError {
    InputError::Clipboard(error.to_string())
}

struct Owner(HWND);
impl Owner {
    fn new() -> Result<Self, InputError> {
        // SAFETY: STATIC is a predefined class. This message-only window stays on the calling thread.
        unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!(""),
                WINDOW_STYLE::default(),
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                None,
                None,
                None,
            )
        }
        .map(Self)
        .map_err(clipboard_error)
    }
}
impl Drop for Owner {
    fn drop(&mut self) {
        // SAFETY: The window was created on this thread and the clipboard has been closed.
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

#[cfg(test)]
pub(super) fn check_owner_window(while_open: impl FnOnce()) {
    use windows::Win32::UI::WindowsAndMessaging::IsWindow;

    let owner = Owner::new().unwrap();
    let hwnd = owner.0;
    // SAFETY: IsWindow checks the handle without dereferencing it, including after destruction.
    assert!(unsafe { IsWindow(hwnd) }.as_bool());
    while_open();
    drop(owner);
    assert!(!unsafe { IsWindow(hwnd) }.as_bool());
}

struct Open;
impl Open {
    fn acquire(owner: Option<HWND>) -> Result<Self, InputError> {
        // SAFETY: The optional owner stays alive during retry and until CloseClipboard returns.
        retry_open(
            || unsafe { OpenClipboard(owner.as_ref()) },
            std::thread::sleep,
        )?;
        Ok(Self)
    }

    fn available(&self, format: u32) -> bool {
        // SAFETY: This guard keeps format checks and data retrieval in one open interval.
        unsafe { IsClipboardFormatAvailable(format) }.is_ok()
    }

    fn data(&self, format: u32) -> Result<(Lock, usize), InputError> {
        // SAFETY: All formats requested here store data in a clipboard-owned HGLOBAL.
        let handle = unsafe { HGLOBAL(GetClipboardData(format).map_err(clipboard_error)?.0) };
        let lock = Lock::acquire(handle)?;
        // SAFETY: The handle stays locked until the returned guard drops.
        Ok((lock, unsafe { GlobalSize(handle) }))
    }

    fn privacy_flag(&self, name: PCWSTR) -> Result<Option<u32>, InputError> {
        let format = registered(name)?;
        if !self.available(format) {
            return Ok(None);
        }
        let (lock, size) = self.data(format)?;
        if size < size_of::<u32>() {
            return Err(InputError::Clipboard(
                "malformed clipboard privacy metadata".into(),
            ));
        }
        // SAFETY: The locked block contains at least one DWORD.
        Ok(Some(unsafe { lock.ptr.cast::<u32>().read_unaligned() }))
    }

    fn excluded(&self) -> Result<bool, InputError> {
        excluded_by_policy(
            self.available(registered(w!(
                "ExcludeClipboardContentFromMonitorProcessing"
            ))?),
            self.available(registered(w!("Clipboard Viewer Ignore"))?),
            || self.privacy_flag(w!("CanIncludeInClipboardHistory")),
            || self.privacy_flag(w!("CanUploadToCloudClipboard")),
        )
    }

    fn ordinary_payload_allowed(&self) -> Result<bool, InputError> {
        // Inspect formats while this same guard owns the clipboard. A file
        // drop can also advertise its absolute paths as Unicode text.
        Ok(allow_ordinary_payload(self.excluded()?, |format| {
            self.available(format)
        }))
    }

    fn text(&self) -> Result<Option<String>, InputError> {
        if !self.available(CF_UNICODETEXT) {
            return Ok(None);
        }
        let (lock, size) = self.data(CF_UNICODETEXT)?;
        let limit = (size / size_of::<u16>()).min(MAX_CLIPBOARD_UTF8_BYTES + 1);
        let mut units = Vec::new();
        for i in 0..limit {
            // SAFETY: The index is bounded by GlobalSize. Do not interpret padding after NUL.
            let unit = unsafe { lock.ptr.add(i).read_unaligned() };
            if unit == 0 {
                return decode_text(&units).map(Some);
            }
            units.push(unit);
        }
        Err(InputError::Clipboard(
            "oversized or unterminated Unicode text".into(),
        ))
    }

    fn image(self) -> Result<Option<ClipboardImageData>, InputError> {
        let png = registered(w!("PNG"))?;
        let seq = clipboard_sequence();
        let present = [
            self.available(png),
            self.available(CF_DIBV5),
            self.available(CF_DIB),
        ];
        if !present.iter().any(|&ok| ok) {
            return Ok(None);
        }
        let mut open = Some(self);
        let mut aborted = false;
        read_image_with_fallback(
            |fmt| {
                let (idx, win_fmt, limit) = match fmt {
                    ImageFormat::Png => (0, png, MAX_CLIPBOARD_IMAGE_BYTES),
                    ImageFormat::DibV5 => (1, CF_DIBV5, MAX_CLIPBOARD_DIB_BYTES),
                    ImageFormat::Dib => (2, CF_DIB, MAX_CLIPBOARD_DIB_BYTES),
                };
                if aborted || !present[idx] {
                    return Ok(None);
                }
                if open.is_none() {
                    let reopened = Open::acquire(None)?;
                    if clipboard_sequence() != seq || !reopened.ordinary_payload_allowed()? {
                        aborted = true;
                        return Ok(None);
                    }
                    open = Some(reopened);
                }
                let guard = open.as_ref().unwrap();
                if !guard.available(win_fmt) {
                    return Ok(None);
                }
                let bytes = {
                    let (lock, len) = guard.data(win_fmt)?;
                    if !(1..=limit).contains(&len) {
                        return Err(InputError::Clipboard(
                            "invalid clipboard image length".into(),
                        ));
                    }
                    // SAFETY: Copy only the bounded locked allocation. No borrowed data escapes.
                    unsafe { std::slice::from_raw_parts(lock.ptr.cast::<u8>(), len) }.to_vec()
                };
                // Release the Win32 clipboard handle before running image codec work.
                open.take();
                Ok(Some(bytes))
            },
            |fmt, bytes| match fmt {
                ImageFormat::Png => image::verified_png(bytes),
                ImageFormat::DibV5 | ImageFormat::Dib => image::dib_to_png(&bytes),
            },
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ImageFormat {
    Png,
    DibV5,
    Dib,
}

fn read_image_with_fallback(
    mut fetch: impl FnMut(ImageFormat) -> Result<Option<Vec<u8>>, InputError>,
    mut decode: impl FnMut(ImageFormat, Vec<u8>) -> Result<ClipboardImageData, InputError>,
) -> Result<Option<ClipboardImageData>, InputError> {
    let mut last_err = None;
    for fmt in [ImageFormat::Png, ImageFormat::DibV5, ImageFormat::Dib] {
        let bytes = match fetch(fmt) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => continue,
            Err(err) if err.is_busy_error() => return Err(err),
            Err(err) => {
                tracing::debug!(format = ?fmt, "clipboard image fetch failed; trying next format");
                last_err = Some(err);
                continue;
            }
        };
        match decode(fmt, bytes) {
            Ok(image) => return Ok(Some(image)),
            Err(err) => {
                tracing::debug!(format = ?fmt, "clipboard image decode failed; trying fallback format");
                last_err = Some(err);
            }
        }
    }
    match last_err {
        Some(err) => Err(err),
        None => Ok(None),
    }
}

fn allow_ordinary_payload(excluded: bool, available: impl FnOnce(u32) -> bool) -> bool {
    !excluded && !available(CF_HDROP)
}

fn registered(name: PCWSTR) -> Result<u32, InputError> {
    // SAFETY: Callers supply static, NUL-terminated UTF-16 format names.
    match unsafe { RegisterClipboardFormatW(name) } {
        0 => Err(clipboard_error(Error::from_win32())),
        format => Ok(format),
    }
}

fn excluded_by_policy(
    exclude: bool,
    ignore: bool,
    history: impl FnOnce() -> Result<Option<u32>, InputError>,
    upload: impl FnOnce() -> Result<Option<u32>, InputError>,
) -> Result<bool, InputError> {
    Ok(exclude
        || ignore
        || !matches!(history()?, None | Some(1))
        || !matches!(upload()?, None | Some(1)))
}

impl Drop for Open {
    fn drop(&mut self) {
        // SAFETY: Constructed once per successful OpenClipboard on the same thread.
        let _ = unsafe { CloseClipboard() };
    }
}

fn commit_if(
    allow: impl FnOnce() -> bool,
    commit: impl FnOnce() -> Result<(), InputError>,
) -> Result<bool, InputError> {
    if !allow() {
        return Ok(false);
    }
    commit()?;
    Ok(true)
}

struct Allocation(HGLOBAL);
impl Allocation {
    fn allocate(
        len: usize,
        fill: impl FnOnce(&mut [u8]) -> Result<(), InputError>,
    ) -> Result<Self, InputError> {
        // SAFETY: Input lengths are bounded. Zero any allocator padding visible via GlobalSize.
        let allocation = Self(
            unsafe { GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, len) }.map_err(clipboard_error)?,
        );
        {
            let lock = Lock::acquire(allocation.0)?;
            // SAFETY: The newly allocated block is exclusively owned and at least `len` bytes long.
            let slice = unsafe { std::slice::from_raw_parts_mut(lock.ptr.cast::<u8>(), len) };
            fill(slice)?;
        }
        Ok(allocation)
    }

    fn copy(bytes: &[u8]) -> Result<Self, InputError> {
        Self::allocate(bytes.len(), |dst| {
            dst.copy_from_slice(bytes);
            Ok(())
        })
    }

    fn publish_if<const N: usize>(
        formats: [(u32, Self); N],
        allow: impl FnOnce() -> bool,
    ) -> Result<bool, InputError> {
        let owner = Owner::new()?;
        let _open = Open::acquire(Some(owner.0))?;
        commit_if(allow, move || {
            // SAFETY: The live window owns the clipboard after EmptyClipboard succeeds.
            unsafe { EmptyClipboard() }.map_err(clipboard_error)?;
            for (format, allocation) in formats {
                // SAFETY: Each handle is unlocked and moveable. A successful call transfers
                // only this handle, even if publishing a later format fails.
                unsafe { SetClipboardData(format, HANDLE(allocation.0 .0)) }
                    .map_err(clipboard_error)?;
                std::mem::forget(allocation);
            }
            Ok(())
        })
    }
}

impl Drop for Allocation {
    fn drop(&mut self) {
        // SAFETY: Ownership has not passed to the system and no locks remain.
        let _ = unsafe { GlobalFree(self.0) };
    }
}

struct Lock {
    handle: HGLOBAL,
    ptr: *mut u16,
}

impl Lock {
    fn acquire(handle: HGLOBAL) -> Result<Self, InputError> {
        // SAFETY: Callers retain the allocation or the open clipboard through the lock's lifetime.
        let ptr = unsafe { GlobalLock(handle) }.cast::<u16>();
        if ptr.is_null() {
            return Err(clipboard_error(Error::from_win32()));
        }
        Ok(Self { handle, ptr })
    }
}
impl Drop for Lock {
    fn drop(&mut self) {
        // SAFETY: Balances exactly one successful lock. A zero lock count also returns FALSE.
        let _ = unsafe { GlobalUnlock(self.handle) };
    }
}

/// A local-only result. Never include paths in diagnostics.
pub enum FileDropRead {
    Excluded,
    Unavailable,
    Files(Vec<PathBuf>),
}

#[derive(Default)]
pub struct Win32ClipboardBridge;
impl Win32ClipboardBridge {
    pub fn new() -> Self {
        Self
    }

    /// Return local paths only. The caller is responsible for file access policy.
    pub fn read_file_drop(&self) -> Result<Option<Vec<PathBuf>>, InputError> {
        match self.read_file_drop_detailed()? {
            FileDropRead::Files(files) => Ok(Some(files)),
            FileDropRead::Excluded | FileDropRead::Unavailable => Ok(None),
        }
    }

    /// Keep policy and format checks in the same open interval as the read.
    pub fn read_file_drop_detailed(&self) -> Result<FileDropRead, InputError> {
        let open = Open::acquire(None)?;
        if open.excluded()? {
            return Ok(FileDropRead::Excluded);
        }
        if !open.available(CF_HDROP) {
            return Ok(FileDropRead::Unavailable);
        }
        // SAFETY: CF_HDROP is a clipboard-owned HGLOBAL valid while Open is alive.
        let handle = unsafe { HGLOBAL(GetClipboardData(CF_HDROP).map_err(clipboard_error)?.0) };
        // SAFETY: The clipboard is still held on this thread.
        let size = unsafe { GlobalSize(handle) };
        if !(20..=MAX_HDROP_BYTES).contains(&size) {
            return Err(InputError::Clipboard("invalid file drop size".into()));
        }
        let lock = Lock::acquire(handle)?;
        // SAFETY: The slice is bounded by GlobalSize and cannot outlive the lock.
        let bytes = unsafe { std::slice::from_raw_parts(lock.ptr.cast::<u8>(), size) };
        parse_dropfiles(bytes).map(FileDropRead::Files)
    }

    pub fn read_clipboard(&self) -> Result<Option<ClipboardPayload>, InputError> {
        let open = Open::acquire(None)?;
        if !open.ordinary_payload_allowed()? {
            return Ok(None);
        }
        if let Some(text) = open.text()?.filter(|s| !s.is_empty()) {
            return Ok(Some(ClipboardPayload::Text(text)));
        }
        Ok(open.image()?.map(ClipboardPayload::Image))
    }

    pub fn read_image(&self) -> Result<Option<ClipboardImageData>, InputError> {
        let open = Open::acquire(None)?;
        if !open.ordinary_payload_allowed()? {
            return Ok(None);
        }
        open.image()
    }

    pub fn write_image(&self, png_bytes: &[u8]) -> Result<(u32, u32), InputError> {
        self.write_image_if(png_bytes, || true)?
            .ok_or_else(|| InputError::Clipboard("image write cancelled".into()))
    }

    /// Recheck permission after decoding and opening. A denial leaves the clipboard intact.
    /// The callback runs with the clipboard open and must not reenter it.
    pub fn write_image_if(
        &self,
        png_bytes: &[u8],
        allow: impl FnOnce() -> bool,
    ) -> Result<Option<(u32, u32)>, InputError> {
        // Decode directly into the CF_DIB HGLOBAL in-place so large 4K/8K images do not
        // hold duplicate full-frame buffers during clipboard publication.
        let (width, height, preview) =
            image::write_png_as_dib(png_bytes, |len, fill| Allocation::allocate(len, fill))?;
        let png = registered(w!("PNG"))?;
        let original = Allocation::copy(png_bytes)?;
        let written = Allocation::publish_if([(png, original), (CF_DIB, preview)], allow)?;
        Ok(written.then_some((width, height)))
    }

    /// Recheck permission with the clipboard open, just before clearing it.
    /// Returns false without changing the clipboard if permission was withdrawn.
    pub fn write_text_if(
        &self,
        text: &str,
        allow: impl FnOnce() -> bool,
    ) -> Result<bool, InputError> {
        validate_text(text)?;
        // Preserve line endings so the received bytes and echo digest stay in sync.
        let bytes: Vec<_> = text
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect();
        Allocation::publish_if([(CF_UNICODETEXT, Allocation::copy(&bytes)?)], allow)
    }
}

impl ClipboardBridge for Win32ClipboardBridge {
    fn read_text(&self) -> Result<Option<String>, InputError> {
        let open = Open::acquire(None)?;
        if !open.ordinary_payload_allowed()? {
            return Ok(None);
        }
        open.text()
    }

    fn write_text(&self, text: &str) -> Result<(), InputError> {
        self.write_text_if(text, || true).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file_drop(names: &[&str]) -> Vec<u8> {
        let mut data = vec![0; 24];
        data[0] = 24;
        data[16] = 1;
        for s in names.iter().copied().chain([""]) {
            data.extend(s.encode_utf16().chain([0]).flat_map(u16::to_le_bytes));
        }
        data
    }

    #[test]
    fn file_drop_never_falls_through_to_secondary_clipboard_formats() {
        assert!(!allow_ordinary_payload(true, |_| panic!(
            "excluded clipboard"
        )));
        for secondary in [CF_UNICODETEXT, CF_DIB, CF_DIBV5] {
            assert!(!allow_ordinary_payload(false, |f| f == CF_HDROP || f == secondary));
            assert!(allow_ordinary_payload(false, |f| f == secondary));
        }
        assert!(!allow_ordinary_payload(false, |f| f == CF_HDROP));
    }

    #[test]
    fn file_drop_requires_terminator_beyond_retained_paths() {
        for count in [32, 40] {
            let mut names = vec!["first"; count];
            names[31] = "last retained";
            names[32..].fill("ignored");
            let mut bytes = file_drop(&names);
            let paths = parse_dropfiles(&bytes).unwrap();
            assert_eq!(paths.len(), 32);
            assert_eq!(paths[31], PathBuf::from("last retained"));
            bytes.truncate(bytes.len() - 2);
            assert!(parse_dropfiles(&bytes).is_err());
        }
    }

    #[test]
    fn file_drop_unicode_paths_stop_at_empty_and_ignore_controls() {
        let names = [r"C:\자료\한글.txt", r"D:\folder\📂.png"];
        let bytes = file_drop(&[names[0], "bad\nname", names[1], "", "ignored"]);
        assert_eq!(parse_dropfiles(&bytes).unwrap(), names.map(PathBuf::from));
        assert!(parse_dropfiles(&file_drop(&[])).unwrap().is_empty());
        assert_eq!(parse_dropfiles(&file_drop(&["x"; 40])).unwrap().len(), 32);
    }

    #[test]
    fn shell_header_odd_offset_and_allocation_padding() {
        for offset in [20, 21, 24] {
            let mut data = file_drop(&[r"C:\sample.txt"]);
            data.drain(offset..24);
            data[0] = offset as u8;
            for padding in [0, 1] {
                data.resize(data.len() + padding, 0xaa);
                assert_eq!(
                    parse_dropfiles(&data).unwrap(),
                    [PathBuf::from(r"C:\sample.txt")]
                );
            }
        }
    }

    #[test]
    fn legacy_ansi_requires_ascii_names_and_a_list_terminator() {
        let mut data = vec![0; 21];
        data[0] = 21;
        data.extend_from_slice(b"C:\\a\0D:\\b\0");
        assert!(parse_dropfiles(&data).is_err());
        data.extend([0, 0xff]);
        assert_eq!(
            parse_dropfiles(&data).unwrap(),
            [r"C:\a", r"D:\b"].map(PathBuf::from)
        );
        data[24] = 0x80;
        assert!(parse_dropfiles(&data).is_err());
    }

    #[test]
    fn file_drop_rejects_bad_header_encoding_and_unterminated_list() {
        let mut data = file_drop(&["x"]);
        for len in 0..data.len() {
            assert!(parse_dropfiles(&data[..len]).is_err());
        }
        for offset in [0, 19, 255] {
            data[0] = offset;
            assert!(parse_dropfiles(&data).is_err());
        }
        data[0] = 24;
        data[25] = 0xd8;
        assert!(parse_dropfiles(&data).is_err());
        let mut huge = file_drop(&[]);
        huge.resize(MAX_HDROP_BYTES + 1, 0);
        assert!(parse_dropfiles(&huge).is_err());
    }

    #[test]
    fn denied_commit_drops_both_prepared_buffers_without_publishing() {
        use std::rc::Rc;

        let buffers = [Rc::new(()), Rc::new(())];
        let prepared = buffers.clone();
        let written = commit_if(
            || false,
            move || {
                drop(prepared);
                panic!("denied write reached the clipboard")
            },
        )
        .unwrap();
        assert!(!written);
        assert!(buffers.iter().all(|b| Rc::strong_count(b) == 1));
    }

    #[test]
    fn commit_checks_permission_before_writing_and_propagates_failure() {
        let checked = std::cell::Cell::new(false);
        let mut writes = 0;
        let written = commit_if(
            || !checked.replace(true),
            || {
                assert!(checked.get());
                writes += 1;
                Ok(())
            },
        )
        .unwrap();
        assert!(written);
        assert_eq!(writes, 1);
        assert!(commit_if(|| true, || Err(InputError::Clipboard("failed".into()))).is_err());
    }

    #[test]
    fn invalid_input_never_reaches_the_write_gate() {
        let bridge = Win32ClipboardBridge::new();
        let unexpected = || panic!("invalid input reached the write gate");
        assert!(bridge.write_text_if("a\0b", unexpected).is_err());
        assert!(bridge.write_image_if(b"invalid", unexpected).is_err());
    }

    #[test]
    fn respects_all_exclusions_before_fetching_any_payload() {
        let unused = || panic!("privacy metadata fetched after exclusion");
        assert!(excluded_by_policy(true, false, unused, unused).unwrap());
        assert!(excluded_by_policy(false, true, unused, unused).unwrap());
        for history in [None, Some(0), Some(1), Some(2)] {
            for upload in [None, Some(0), Some(1), Some(u32::MAX)] {
                let blocked =
                    excluded_by_policy(false, false, || Ok(history), || Ok(upload)).unwrap();
                assert_eq!(
                    blocked,
                    history.unwrap_or(1) != 1 || upload.unwrap_or(1) != 1
                );
            }
        }
        let corrupt = || Err(InputError::Clipboard("corrupt".into()));
        assert!(excluded_by_policy(false, false, corrupt, unused).is_err());
        assert!(excluded_by_policy(false, false, || Ok(None), corrupt).is_err());
    }

    #[test]
    fn debug_never_formats_clipboard_contents() {
        let text = ClipboardPayload::Text("sensitive".into());
        let image = ClipboardImageData {
            width: 2,
            height: 3,
            png_bytes: vec![111, 222, 123],
        };
        assert_eq!(format!("{text:?}"), "Text { len: 9 }");
        assert_eq!(
            format!("{image:?}"),
            "ClipboardImageData { width: 2, height: 3, len: 3 }"
        );
        assert_eq!(
            format!("{:?}", ClipboardPayload::Image(image)),
            "Image(ClipboardImageData { width: 2, height: 3, len: 3 })"
        );
    }

    #[test]
    fn digest_normalizes_only_crlf_and_preserves_trailing_newlines() {
        let digest = |s: &str| clipboard_digest(&ClipboardPayload::Text(s.into()));
        assert_eq!(digest("\r\n한글\n\r\n🙂\r\n"), digest("\n한글\n\n🙂\n"));
        assert_ne!(digest("a\r\r\nb"), digest("a\r\nb"));
        assert_ne!(digest("a\rb"), digest("a\nb"));
        assert_ne!(digest("a\r\n"), digest("a"));
    }

    #[test]
    fn digest_is_stable_and_binds_kind_dimensions_and_content() {
        let text = ClipboardPayload::Text("same".into());
        let image = |width, height, bytes: &[u8]| {
            ClipboardPayload::Image(ClipboardImageData {
                width,
                height,
                png_bytes: bytes.to_vec(),
            })
        };
        let digest = clipboard_digest(&image(2, 3, b"same"));
        assert_eq!(digest, clipboard_digest(&image(2, 3, b"same")));
        assert_ne!(digest, clipboard_digest(&image(3, 2, b"same")));
        assert_ne!(digest, clipboard_digest(&image(2, 3, b"other")));
        assert_ne!(digest, clipboard_digest(&text));
        assert_eq!(
            clipboard_digest(&text),
            <[u8; 32]>::from(Sha256::digest(b"text\0same"))
        );
    }

    #[test]
    fn utf8_limit_applies_after_decoding_and_before_opening() {
        for mut text in [
            "x".repeat(MAX_CLIPBOARD_UTF8_BYTES),
            "한".repeat(MAX_CLIPBOARD_UTF8_BYTES / 3) + "x",
            "🦀".repeat(MAX_CLIPBOARD_UTF8_BYTES / 4),
        ] {
            assert_eq!(text.len(), MAX_CLIPBOARD_UTF8_BYTES);
            validate_text(&text).unwrap();
            assert_eq!(
                decode_text(&text.encode_utf16().collect::<Vec<_>>()).unwrap(),
                text
            );
            text.push('x');
            assert!(validate_text(&text).is_err());
            assert!(decode_text(&text.encode_utf16().collect::<Vec<_>>()).is_err());
        }
        assert!(decode_text(&[0xd800]).is_err());
    }

    #[test]
    fn only_busy_errors_retry_five_times_at_fifty_ms() {
        for succeed_after in [0, 1, 5, 6] {
            let mut attempts = 0;
            let mut sleeps = Vec::new();
            let result = retry_open(
                || {
                    attempts += 1;
                    if attempts <= succeed_after {
                        Err(Error::from_hresult(HRESULT::from_win32(
                            ERROR_ACCESS_DENIED.0,
                        )))
                    } else {
                        Ok(())
                    }
                },
                |delay| sleeps.push(delay),
            );
            assert_eq!(result.is_ok(), succeed_after <= 5);
            assert_eq!(attempts, 1 + succeed_after.min(5));
            assert_eq!(
                sleeps,
                vec![Duration::from_millis(50); succeed_after.min(5)]
            );
        }
        for code in [ERROR_ACCESS_DENIED, ERROR_BUSY] {
            let mut sleeps = 0;
            let err = retry_open(
                || Err(Error::from_hresult(HRESULT::from_win32(code.0))),
                |_| sleeps += 1,
            )
            .unwrap_err();
            assert_eq!(sleeps, 5);
            assert!(err.is_busy_error());
        }
        assert!(!retry_open(
            || Err(Error::from_hresult(HRESULT::from_win32(87))),
            |_| panic!("invalid parameters must fail immediately")
        )
        .unwrap_err()
        .is_busy_error());
    }

    #[test]
    fn image_read_falls_back_from_corrupt_png_through_dibv5_to_dib() {
        let sample = |tag: u8| ClipboardImageData {
            width: 1,
            height: 1,
            png_bytes: vec![tag],
        };

        // 1. Corrupt PNG falls back to CF_DIBV5.
        let mut tried = Vec::new();
        let img = read_image_with_fallback(
            |fmt| {
                tried.push(fmt);
                match fmt {
                    ImageFormat::Png => Ok(Some(b"not-a-png".to_vec())),
                    ImageFormat::DibV5 => Ok(Some(b"dibv5-ok".to_vec())),
                    ImageFormat::Dib => panic!("should stop after DIBV5 succeeds"),
                }
            },
            |fmt, bytes| match fmt {
                ImageFormat::Png => Err(InputError::Clipboard("corrupt png".into())),
                ImageFormat::DibV5 if bytes == b"dibv5-ok" => Ok(sample(5)),
                _ => Err(InputError::Clipboard("unexpected".into())),
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(img.png_bytes, [5]);
        assert_eq!(tried, [ImageFormat::Png, ImageFormat::DibV5]);

        // 2. Oversized/invalid PNG + corrupt CF_DIBV5 falls back to CF_DIB.
        tried.clear();
        let img = read_image_with_fallback(
            |fmt| {
                tried.push(fmt);
                match fmt {
                    ImageFormat::Png => Err(InputError::Clipboard("invalid length".into())),
                    ImageFormat::DibV5 => Ok(Some(b"bad-v5".to_vec())),
                    ImageFormat::Dib => Ok(Some(b"dib-ok".to_vec())),
                }
            },
            |fmt, bytes| match fmt {
                ImageFormat::Dib if bytes == b"dib-ok" => Ok(sample(8)),
                _ => Err(InputError::Clipboard("decode failed".into())),
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(img.png_bytes, [8]);
        assert_eq!(
            tried,
            [ImageFormat::Png, ImageFormat::DibV5, ImageFormat::Dib]
        );

        // 3. All available formats failing returns Err; no formats returns Ok(None).
        assert!(read_image_with_fallback(
            |fmt| match fmt {
                ImageFormat::Png => Ok(Some(b"bad".to_vec())),
                _ => Ok(None),
            },
            |_, _| Err(InputError::Clipboard("corrupt".into())),
        )
        .is_err());
        assert!(
            read_image_with_fallback(|_| Ok(None), |_, _| unreachable!())
                .unwrap()
                .is_none()
        );
    }
}

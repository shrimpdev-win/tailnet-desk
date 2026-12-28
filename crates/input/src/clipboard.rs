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
                CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardOwner,
                GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard,
                RegisterClipboardFormatW, SetClipboardData,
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
use zeroize::Zeroize;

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

impl ClipboardPayload {
    /// A shared text frame represents a nonempty copy, not a clipboard clear.
    pub fn from_shared_text(mut bytes: Vec<u8>) -> Result<Self, InputError> {
        if bytes.is_empty() || bytes.len() > MAX_CLIPBOARD_UTF8_BYTES {
            bytes.zeroize();
            return Err(InputError::Clipboard("invalid shared text length".into()));
        }
        let mut text = String::from_utf8(bytes).map_err(|error| {
            error.into_bytes().zeroize();
            InputError::Clipboard("invalid shared UTF-8 text".into())
        })?;
        validate_text(&text).inspect_err(|_| text.zeroize())?;
        Ok(Self::Text(text))
    }

    /// Derive dimensions from the stream. Unlike an HGLOBAL, a frame has no padding.
    pub fn from_shared_png(bytes: Vec<u8>) -> Result<Self, InputError> {
        let len = bytes.len();
        let mut image = image::verified_png(bytes)?;
        if image.png_bytes.len() != len {
            image.png_bytes.zeroize();
            return Err(InputError::Clipboard("trailing shared PNG data".into()));
        }
        Ok(Self::Image(image))
    }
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

fn decode_text(units: impl Iterator<Item = u16>) -> Result<String, InputError> {
    let mut text = String::new();
    for character in char::decode_utf16(units) {
        let character = character.map_err(|_| InputError::Clipboard("invalid UTF-16".into()))?;
        if character == '\0' {
            return Ok(text);
        }
        let len = character.len_utf8();
        if text.len() + len > MAX_CLIPBOARD_UTF8_BYTES {
            break;
        }
        text.try_reserve(len)
            .map_err(|_| InputError::ClipboardMemory)?;
        text.push(character);
    }
    Err(InputError::Clipboard(
        "oversized or unterminated Unicode text".into(),
    ))
}

pub(crate) fn parse_dropfiles(bytes: &[u8]) -> Result<Vec<PathBuf>, InputError> {
    let mut files = Vec::new();
    visit_dropfiles(bytes, |path| {
        // Keep validating the list even beyond the legacy retention limit.
        if files.len() < MAX_CLIPBOARD_FILE_DROP && !path.chars().any(char::is_control) {
            files.push(PathBuf::from(path));
        }
        Ok::<_, InputError>(())
    })?;
    Ok(files)
}

#[derive(Debug, thiserror::Error)]
pub enum StrictFileDropError {
    #[error("too many files")]
    Limit,
    #[error("file drop unavailable")]
    Input(#[from] InputError),
}

fn parse_dropfiles_strict(bytes: &[u8], limit: usize) -> Result<Vec<PathBuf>, StrictFileDropError> {
    let mut files = Vec::new();
    visit_dropfiles(bytes, |path| {
        if path.chars().any(char::is_control) {
            return Err(InputError::Clipboard("invalid file drop".into()).into());
        }
        if files.len() >= limit {
            return Err(StrictFileDropError::Limit);
        }
        files.push(PathBuf::from(path));
        Ok(())
    })?;
    Ok(files)
}

fn visit_dropfiles<E: From<InputError>>(
    bytes: &[u8],
    mut visit: impl FnMut(String) -> Result<(), E>,
) -> Result<(), E> {
    const HEADER: usize = 20;
    let invalid = || E::from(InputError::Clipboard("invalid file drop".into()));
    if !(HEADER..=MAX_HDROP_BYTES).contains(&bytes.len()) {
        return Err(invalid());
    }
    let offset = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
    let wide = u32::from_le_bytes(bytes[16..HEADER].try_into().unwrap());
    if !(HEADER..=bytes.len()).contains(&offset) {
        return Err(invalid());
    }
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
            return Ok(());
        } else {
            visit(String::from_utf16(&name).map_err(|_| invalid())?)?;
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
    use windows::Win32::Foundation::{
        ERROR_COMMITMENT_LIMIT, ERROR_NOT_ENOUGH_MEMORY, ERROR_NO_SYSTEM_RESOURCES, E_OUTOFMEMORY,
    };
    if [
        E_OUTOFMEMORY,
        ERROR_NOT_ENOUGH_MEMORY.to_hresult(),
        ERROR_NO_SYSTEM_RESOURCES.to_hresult(),
        ERROR_COMMITMENT_LIMIT.to_hresult(),
    ]
    .contains(&error.code())
    {
        InputError::ClipboardMemory
    } else {
        InputError::Clipboard(error.to_string())
    }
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

    fn for_sharing(expected: u32) -> Result<Option<Self>, InputError> {
        let open = Self::acquire(None)?;
        if expected == 0 || clipboard_sequence() != expected {
            return Err(InputError::ClipboardBusy);
        }
        Ok(open.ordinary_payload_allowed()?.then_some(open))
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
        // Decode straight from the lock, stopping at NUL without a second UTF-16 buffer.
        let units = (0..limit).map(|i| {
            // SAFETY: The index is bounded by GlobalSize and the lock remains held.
            unsafe { lock.ptr.add(i).read_unaligned() }
        });
        decode_text(units).map(Some)
    }

    // WM_RENDERFORMAT can advance the number. Only follow it while the same
    // Open guard still excludes other writers, never after dropping it for a codec.
    fn after_render(&self, seq: &mut u32) -> Result<(), InputError> {
        let rendered = clipboard_sequence();
        if rendered != *seq {
            if rendered == 0
                || !self.ordinary_payload_allowed()?
                || clipboard_sequence() != rendered
            {
                return Err(InputError::ClipboardBusy);
            }
            *seq = rendered;
        }
        Ok(())
    }

    fn image(self, seq: &mut u32) -> Result<Option<ClipboardImageData>, InputError> {
        self.image_with(seq, |_, snapshot| snapshot.decode())
    }

    fn image_with(
        self,
        seq: &mut u32,
        decode: impl FnMut(ImageFormat, image::Snapshot) -> Result<ClipboardImageData, InputError>,
    ) -> Result<Option<ClipboardImageData>, InputError> {
        let mut open = Some(self);
        read_image_with_fallback(
            |fmt| {
                if open.is_none() {
                    // A different or newly excluded copy cancels the entire fallback,
                    // not just this format. Never carry over a previous codec error.
                    open = Some(Open::for_sharing(*seq)?.ok_or(InputError::ClipboardBusy)?);
                }
                let (win_fmt, limit) = match fmt {
                    ImageFormat::Png => (registered(w!("PNG"))?, MAX_CLIPBOARD_IMAGE_BYTES),
                    ImageFormat::MimePng => {
                        (registered(w!("image/png"))?, MAX_CLIPBOARD_IMAGE_BYTES)
                    }
                    ImageFormat::DibV5 => (CF_DIBV5, MAX_CLIPBOARD_DIB_BYTES),
                    ImageFormat::Dib => (CF_DIB, MAX_CLIPBOARD_DIB_BYTES),
                };
                let guard = open.as_ref().unwrap();
                if !guard.available(win_fmt) {
                    return Ok(None);
                }
                let snapshot = {
                    let data = guard.data(win_fmt);
                    guard.after_render(seq)?;
                    let (lock, len) = data?;
                    if len == 0
                        || (len > limit && matches!(fmt, ImageFormat::DibV5 | ImageFormat::Dib))
                    {
                        return Err(InputError::Clipboard(
                            "invalid clipboard image length".into(),
                        ));
                    }
                    // SAFETY: Even for a larger HGLOBAL, inspect at most the format limit
                    // while locked. Only a complete PNG may end before the allocation does.
                    let bytes = unsafe {
                        std::slice::from_raw_parts(lock.ptr.cast::<u8>(), len.min(limit))
                    };
                    image::Snapshot::copy(fmt, bytes)?
                };
                // Release the Win32 clipboard handle before running image codec work.
                open.take();
                Ok(Some(snapshot))
            },
            decode,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ImageFormat {
    Png,
    MimePng,
    DibV5,
    Dib,
}

fn read_image_with_fallback<T>(
    mut fetch: impl FnMut(ImageFormat) -> Result<Option<T>, InputError>,
    mut decode: impl FnMut(ImageFormat, T) -> Result<ClipboardImageData, InputError>,
) -> Result<Option<ClipboardImageData>, InputError> {
    let mut last_err = None;
    for fmt in [
        ImageFormat::Png,
        ImageFormat::MimePng,
        ImageFormat::DibV5,
        ImageFormat::Dib,
    ] {
        let snapshot = match fetch(fmt) {
            Ok(Some(snapshot)) => snapshot,
            Ok(None) => continue,
            // A failed allocation is not evidence of a broken format. Don't force Windows
            // to synthesize a larger bitmap or hide the failure behind a later codec error.
            Err(err @ (InputError::ClipboardBusy | InputError::ClipboardMemory)) => {
                return Err(err)
            }
            Err(err) => {
                tracing::debug!(format = ?fmt, "clipboard image fetch failed; trying next format");
                last_err = Some(err);
                continue;
            }
        };
        match decode(fmt, snapshot) {
            Ok(image) => return Ok(Some(image)),
            Err(err @ InputError::ClipboardMemory) => return Err(err),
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

/// Text comes first. An image still counts when there is no usable text.
fn text_or_image(
    text: Result<Option<String>, InputError>,
    image: impl FnOnce() -> Result<Option<ClipboardImageData>, InputError>,
) -> Result<Option<ClipboardPayload>, InputError> {
    let no_text = match text {
        Ok(Some(text)) if !text.is_empty() => return Ok(Some(ClipboardPayload::Text(text))),
        Ok(_) => Ok(None),
        Err(err @ InputError::ClipboardMemory) => return Err(err),
        Err(error) => Err(error),
    };
    match image()? {
        Some(image) => Ok(Some(ClipboardPayload::Image(image))),
        None => no_text,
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

/// What became of a write.
#[derive(Debug)]
pub struct ClipboardWrite {
    /// The number of the clipboard with what was written. Also there if only a part could be
    /// written. `None` if nothing was changed, or if somebody else has copied since.
    pub sequence: Option<u32>,
    /// `false` if it was not allowed.
    pub result: Result<bool, InputError>,
}

impl From<InputError> for ClipboardWrite {
    fn from(error: InputError) -> Self {
        Self {
            sequence: None,
            result: Err(error),
        }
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
    ) -> Result<ClipboardWrite, InputError> {
        let owner = Owner::new()?;
        let open = Open::acquire(Some(owner.0))?;
        let result = commit_if(allow, || {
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
        });
        // Closing it changes the number once more, because Windows adds formats of its own.
        drop(open);
        let sequence = clipboard_sequence();
        // The number was read before this, so it is ours if the clipboard still is.
        // SAFETY: This query takes no handles or pointers and does not open the clipboard.
        let ours = unsafe { GetClipboardOwner() }.is_ok_and(|now| now == owner.0);
        Ok(ClipboardWrite {
            sequence: ours.then_some(sequence),
            result,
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
        self.read_file_drop_with(parse_dropfiles)
    }

    /// Reject the entire selection if any entry would be skipped or exceed the limit.
    pub fn read_file_drop_strict(&self, limit: usize) -> Result<FileDropRead, StrictFileDropError> {
        self.read_file_drop_with(|bytes| parse_dropfiles_strict(bytes, limit))
    }

    fn read_file_drop_with<E: From<InputError>>(
        &self,
        parse: impl FnOnce(&[u8]) -> Result<Vec<PathBuf>, E>,
    ) -> Result<FileDropRead, E> {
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
            return Err(InputError::Clipboard("invalid file drop size".into()).into());
        }
        let lock = Lock::acquire(handle)?;
        // SAFETY: The slice is bounded by GlobalSize and cannot outlive the lock.
        let bytes = unsafe { std::slice::from_raw_parts(lock.ptr.cast::<u8>(), size) };
        parse(bytes).map(FileDropRead::Files)
    }

    /// Check only the visible privacy metadata and file-drop marker. This is a
    /// veto, not authorization: the reader must repeat the checks on its desktop.
    pub fn may_share_at(&self, expected: u32) -> Result<bool, InputError> {
        Ok(Open::for_sharing(expected)?.is_some())
    }

    /// Read the copy selected by a watcher, paste or pull. A delayed
    /// renderer may advance its number while the clipboard is locked. Return
    /// that number so the sender can still reject a subsequent replacement.
    pub fn read_clipboard_at(
        &self,
        expected: u32,
    ) -> Result<(Option<ClipboardPayload>, u32), InputError> {
        self.read_shared_at(expected, true)
    }

    /// Read an authorized copy in the caller's desktop. A text-only request
    /// must not trigger delayed rendering or conversion of any image format.
    pub fn read_shared_at(
        &self,
        expected: u32,
        allow_images: bool,
    ) -> Result<(Option<ClipboardPayload>, u32), InputError> {
        let Some(open) = Open::for_sharing(expected)? else {
            return Ok((None, expected));
        };
        let mut seq = expected;
        let text = open.text();
        open.after_render(&mut seq)?;
        let payload = text_or_image(text, || {
            if allow_images {
                open.image(&mut seq)
            } else {
                Ok(None)
            }
        })?;
        Ok((payload, seq))
    }

    pub fn read_image(&self) -> Result<Option<ClipboardImageData>, InputError> {
        let open = Open::acquire(None)?;
        if !open.ordinary_payload_allowed()? {
            return Ok(None);
        }
        open.image(&mut clipboard_sequence())
    }

    pub fn write_image(&self, png_bytes: &[u8]) -> Result<(u32, u32), InputError> {
        let (size, written) = Self::publish_image(png_bytes, || true)?;
        (written.result?.then_some(size))
            .ok_or_else(|| InputError::Clipboard("image write cancelled".into()))
    }

    /// Recheck permission after decoding and opening. A denial leaves the clipboard intact.
    /// The callback runs with the clipboard open and must not reenter it.
    pub fn write_image_if(&self, png_bytes: &[u8], allow: impl FnOnce() -> bool) -> ClipboardWrite {
        Self::publish_image(png_bytes, allow).map_or_else(Into::into, |(_, written)| written)
    }

    fn publish_image(
        png_bytes: &[u8],
        allow: impl FnOnce() -> bool,
    ) -> Result<((u32, u32), ClipboardWrite), InputError> {
        // Decode directly into the CF_DIB HGLOBAL in-place so large 4K/8K images do not
        // hold duplicate full-frame buffers during clipboard publication.
        let (width, height, preview) =
            image::write_png_as_dib(png_bytes, |len, fill| Allocation::allocate(len, fill))?;
        let png = registered(w!("PNG"))?;
        let original = Allocation::copy(png_bytes)?;
        let written = Allocation::publish_if([(png, original), (CF_DIB, preview)], allow)?;
        Ok(((width, height), written))
    }

    /// Recheck permission with the clipboard open, just before clearing it.
    /// The result is false, and the clipboard as it was, if permission was withdrawn.
    pub fn write_text_if(&self, text: &str, allow: impl FnOnce() -> bool) -> ClipboardWrite {
        Self::publish_text(text, allow).unwrap_or_else(Into::into)
    }

    fn publish_text(
        text: &str,
        allow: impl FnOnce() -> bool,
    ) -> Result<ClipboardWrite, InputError> {
        validate_text(text)?;
        // Preserve line endings so the received bytes and echo digest stay in sync.
        let allocation = Allocation::allocate(utf16_nul_byte_len(text), |dst| {
            encode_utf16_nul_bytes(text, dst);
            Ok(())
        })?;
        Allocation::publish_if([(CF_UNICODETEXT, allocation)], allow)
    }
}

fn utf16_nul_byte_len(text: &str) -> usize {
    (text.encode_utf16().count() + 1) * 2
}

fn encode_utf16_nul_bytes(text: &str, dst: &mut [u8]) {
    let (units, _) = dst.as_chunks_mut::<2>();
    for (chunk, unit) in units.iter_mut().zip(text.encode_utf16().chain([0])) {
        *chunk = unit.to_le_bytes();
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
        self.write_text_if(text, || true).result.map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod delayed_tests {
        include!("clipboard/delayed_tests.rs");
    }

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
    fn file_drop_strict_rejects_mixed_invalid_entries_and_missing_terminator() {
        let controls = file_drop(&["first", "bad\nname", "last"]);
        let mut malformed = file_drop(&["first", "x", "last"]);
        let second = file_drop(&["first"]).len() - 2;
        malformed[second..second + 2].copy_from_slice(&0xd800u16.to_le_bytes());
        let mut incomplete = file_drop(&["valid"; 8]);
        incomplete.truncate(incomplete.len() - 2);
        for bytes in [controls, malformed, incomplete] {
            assert!(matches!(
                parse_dropfiles_strict(&bytes, 8),
                Err(StrictFileDropError::Input(_))
            ));
        }
    }

    #[test]
    fn file_drop_strict_rejects_over_limit_without_truncating() {
        let names = ["a", "b", "c", "d", "e", "f", "g", "한글"];
        assert_eq!(
            parse_dropfiles_strict(&file_drop(&names), 8).unwrap(),
            names.map(PathBuf::from)
        );
        for count in [9, MAX_CLIPBOARD_FILE_DROP + 1] {
            let bytes = file_drop(&vec!["valid"; count]);
            assert!(matches!(
                parse_dropfiles_strict(&bytes, 8),
                Err(StrictFileDropError::Limit)
            ));
        }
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
        for write in [
            bridge.write_text_if("a\0b", unexpected),
            bridge.write_image_if(b"invalid", unexpected),
        ] {
            assert!(write.result.is_err() && write.sequence.is_none());
        }
    }

    /// Runs `test` in a process of its own with a window station without a screen. That has its own
    /// clipboard, so the one of whoever sits at this PC is never touched.
    fn with_a_private_clipboard(name: &str, test: impl FnOnce()) {
        type Handle = *mut std::ffi::c_void;
        #[link(name = "user32")]
        extern "system" {
            fn CreateWindowStationW(n: *const u16, f: u32, a: u32, s: Handle) -> Handle;
            fn SetProcessWindowStation(station: Handle) -> i32;
            fn CreateDesktopW(
                name: *const u16,
                device: *const u16,
                mode: *const std::ffi::c_void,
                flags: u32,
                access: u32,
                security: *const std::ffi::c_void,
            ) -> Handle;
            fn SetThreadDesktop(desktop: Handle) -> i32;
        }
        const CHILD: &str = "TD_PRIVATE_CLIPBOARD";
        const ALL_ACCESS: u32 = 0x1000_0000;
        if std::env::var_os(CHILD).is_none() {
            // An unnamed station is shared by children of the same logon.
            static STATION: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let _guard = STATION.lock().unwrap();
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success() && text.contains("1 passed"), "{text}");
            return;
        }
        let null = std::ptr::null_mut();
        let desktop: Vec<u16> = "clipboard-test\0".encode_utf16().collect();
        // SAFETY: The strings end with NUL, the other pointers may be null, and the handles
        // stay open until this process ends. This thread has no windows yet.
        unsafe {
            let station = CreateWindowStationW(std::ptr::null(), 0, ALL_ACCESS, null);
            assert!(!station.is_null(), "{:?}", Error::from_win32());
            assert_ne!(SetProcessWindowStation(station), 0);
            // Never go on with the clipboard of the person at this PC.
            assert!(!crate::scope::interactive_station());
            let desktop = CreateDesktopW(
                desktop.as_ptr(),
                std::ptr::null(),
                null,
                0,
                ALL_ACCESS,
                null,
            );
            assert!(!desktop.is_null(), "{:?}", Error::from_win32());
            assert_ne!(SetThreadDesktop(desktop), 0);
        }
        test();
    }

    // Share the isolated station with the write tests, never race it in another process.
    fn first_copy_from_a_png_app(bridge: &Win32ClipboardBridge, png: &[u8]) {
        let registered_png = registered(w!("PNG")).unwrap();
        let mime = registered(w!("image/png")).unwrap();
        for (format, with_corrupt_png) in [(registered_png, false), (mime, false), (mime, true)] {
            let picture = (format, Allocation::copy(png).unwrap());
            let written = if with_corrupt_png {
                let broken = (registered_png, Allocation::copy(b"bad").unwrap());
                Allocation::publish_if([broken, picture], || true)
            } else {
                Allocation::publish_if([picture], || true)
            }
            .unwrap();
            assert!(written.result.unwrap());
            let seq = written.sequence.unwrap();
            assert!(bridge.may_share_at(seq).unwrap());
            let (Some(ClipboardPayload::Image(received)), observed) =
                bridge.read_clipboard_at(seq).unwrap()
            else {
                panic!("the first image was not available to automatic sync");
            };
            assert_eq!(received.png_bytes, png);
            assert_eq!(observed, seq);
            assert_eq!(seq, clipboard_sequence());
        }
    }

    #[test]
    fn a_write_gives_the_number_of_its_own_content() {
        let name = "clipboard::tests::a_write_gives_the_number_of_its_own_content";
        with_a_private_clipboard(name, || {
            let bridge = Win32ClipboardBridge::new();
            let mut png = Vec::new();
            let mut encoder = png::Encoder::new(&mut png, 1, 1);
            encoder.set_color(png::ColorType::Rgba);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&[1, 2, 3, 255]).unwrap();
            writer.finish().unwrap();
            first_copy_from_a_png_app(&bridge, &png);
            // With another number, what came from another PC would be sent back to it.
            for image in [false, true] {
                let write = if image {
                    bridge.write_image_if(&png, || true)
                } else {
                    bridge.write_text_if("remote", || true)
                };
                assert!(write.result.unwrap());
                std::thread::sleep(Duration::from_millis(50));
                assert_eq!(write.sequence, Some(clipboard_sequence()));
            }
            // Nothing was written.
            let before = clipboard_sequence();
            let denied = bridge.write_text_if("denied", || false);
            assert!(!denied.result.unwrap() && denied.sequence.is_none());
            assert_eq!(clipboard_sequence(), before);

            // Another program waits with a copy of its own while this one writes.
            for _ in 0..200 {
                let mut other = None;
                let write = bridge.write_text_if("remote", || {
                    let start = std::sync::Arc::new(std::sync::Barrier::new(2));
                    let ready = start.clone();
                    other = Some(std::thread::spawn(move || {
                        ready.wait();
                        // Without a window, so that this thread needs no desktop.
                        while unsafe { OpenClipboard(HWND::default()) }.is_err() {
                            std::hint::spin_loop();
                        }
                        let _open = Open;
                        // SAFETY: The clipboard is open here.
                        unsafe { EmptyClipboard() }.unwrap();
                        clipboard_sequence()
                    }));
                    start.wait();
                    true
                });
                let copied = other.unwrap().join().unwrap();
                assert!(write.result.unwrap());
                assert!(
                    write.sequence < Some(copied),
                    "took the copy of the other one"
                );
            }
        });
    }

    #[test]
    fn invalid_image_preserves_the_first_copy_until_recovery() {
        let name = "clipboard::tests::invalid_image_preserves_the_first_copy_until_recovery";
        with_a_private_clipboard(name, || {
            let bridge = Win32ClipboardBridge::new();
            let first = delayed_tests::rgb_png([1, 2, 3]);
            let next = delayed_tests::rgb_png([4, 5, 6]);
            assert_eq!(bridge.write_image(&first).unwrap(), (1, 1));
            let before = clipboard_sequence();
            let failed = bridge.write_image_if(&next[..next.len() - 1], || true);
            assert!(failed.result.is_err() && failed.sequence.is_none());
            assert_eq!(clipboard_sequence(), before);
            assert_eq!(bridge.read_image().unwrap().unwrap().png_bytes, first);

            let written = bridge.write_image_if(&next, || true);
            assert!(written.result.unwrap());
            let (payload, _) = bridge.read_clipboard_at(written.sequence.unwrap()).unwrap();
            assert_eq!(
                payload,
                Some(ClipboardPayload::from_shared_png(next).unwrap())
            );
        });
    }

    #[test]
    fn shared_png_accepts_oversized_allocation_not_oversized_data() {
        let name = "clipboard::tests::shared_png_accepts_oversized_allocation_not_oversized_data";
        with_a_private_clipboard(name, || {
            let bridge = Win32ClipboardBridge::new();
            let png = delayed_tests::rgb_png([1, 2, 3]);
            let block = Allocation::allocate(MAX_CLIPBOARD_IMAGE_BYTES + 1, |dst| {
                dst[..png.len()].copy_from_slice(&png);
                Ok(())
            })
            .unwrap();
            let format = registered(w!("PNG")).unwrap();
            let written = Allocation::publish_if([(format, block)], || true).unwrap();
            assert!(written.result.unwrap());
            let seq = written.sequence.unwrap();
            let (payload, observed) = bridge.read_shared_at(seq, true).unwrap();
            assert_eq!(observed, seq);
            assert_eq!(
                payload,
                Some(ClipboardPayload::from_shared_png(png).unwrap())
            );
        });
    }

    #[test]
    fn shared_reads_reject_private_copies_and_file_drop_alternates() {
        let name = "clipboard::tests::shared_reads_reject_private_copies_and_file_drop_alternates";
        with_a_private_clipboard(name, || {
            let bridge = Win32ClipboardBridge::new();
            let png = registered(w!("PNG")).unwrap();
            let picture = delayed_tests::rgb_png([1, 2, 3]);
            let excluded = registered(w!("ExcludeClipboardContentFromMonitorProcessing")).unwrap();
            let denied = &0u32.to_le_bytes()[..];
            let files = file_drop(&["test.txt"]);
            for (format, marker) in [
                (excluded, denied),
                (registered(w!("Clipboard Viewer Ignore")).unwrap(), denied),
                (
                    registered(w!("CanIncludeInClipboardHistory")).unwrap(),
                    denied,
                ),
                (registered(w!("CanUploadToCloudClipboard")).unwrap(), denied),
                (CF_HDROP, files.as_slice()),
                (CF_HDROP, denied), // A malformed DROPFILES header must also veto sharing.
            ] {
                let formats = [
                    (format, Allocation::copy(marker).unwrap()),
                    (CF_UNICODETEXT, Allocation::copy(b"o\0k\0\0\0").unwrap()),
                    (png, Allocation::copy(&picture).unwrap()),
                ];
                let written = Allocation::publish_if(formats, || true).unwrap();
                assert!(written.result.unwrap());
                let seq = written.sequence.unwrap();
                assert!(!bridge.may_share_at(seq).unwrap());
                for images in [false, true] {
                    assert_eq!(bridge.read_shared_at(seq, images).unwrap(), (None, seq));
                }
            }
        });
    }

    #[test]
    fn shared_text_requires_bounded_nonempty_utf8_without_nul() {
        let text = "한".repeat(MAX_CLIPBOARD_UTF8_BYTES / 3) + "x";
        let payload = ClipboardPayload::from_shared_text(text.into_bytes()).unwrap();
        assert!(
            matches!(payload, ClipboardPayload::Text(s) if s.len() == MAX_CLIPBOARD_UTF8_BYTES)
        );
        for bytes in [
            Vec::new(),
            vec![0xff],
            b"a\0b".to_vec(),
            vec![b'x'; MAX_CLIPBOARD_UTF8_BYTES + 1],
        ] {
            assert!(ClipboardPayload::from_shared_text(bytes).is_err());
        }
    }

    #[test]
    fn shared_png_requires_one_complete_stream() {
        let png = delayed_tests::rgb_png([1, 2, 3]);
        let mut padded = png.clone();
        padded.push(0);
        assert!(ClipboardPayload::from_shared_png(padded).is_err());
        assert!(ClipboardPayload::from_shared_png(png[..png.len() - 1].to_vec()).is_err());
        let payload = ClipboardPayload::from_shared_png(png.clone()).unwrap();
        assert_eq!(
            payload,
            ClipboardPayload::Image(ClipboardImageData {
                width: 1,
                height: 1,
                png_bytes: png,
            })
        );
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

    // The same steps as write_image_if followed by read_clipboard_at, on private HGLOBALs so
    // that the test never touches the real clipboard.
    #[test]
    fn relayed_image_keeps_its_bytes_and_digest_through_the_clipboard_format() {
        let digest =
            |image: &ClipboardImageData| clipboard_digest(&ClipboardPayload::Image(image.clone()));
        let republish = |png_bytes: &[u8]| {
            let (width, height, preview) =
                image::write_png_as_dib(png_bytes, |len, fill| Allocation::allocate(len, fill))
                    .unwrap();
            let read = |allocation: &Allocation| {
                let lock = Lock::acquire(allocation.0).unwrap();
                // SAFETY: The allocation is live, locked and at least GlobalSize bytes long.
                unsafe {
                    std::slice::from_raw_parts(lock.ptr.cast::<u8>(), GlobalSize(allocation.0))
                }
                .to_vec()
            };
            let stored = read(&Allocation::copy(png_bytes).unwrap());
            assert!(stored.len() >= png_bytes.len());
            let image = image::verified_png(stored).unwrap();
            assert_eq!((image.width, image.height), (width, height));
            // Apps that only understand CF_DIB get a picture of the same size.
            let dib = image::dib_to_png(&read(&preview)).unwrap();
            assert_eq!((dib.width, dib.height), (width, height));
            image
        };

        // A capture without a PNG format is encoded once, then relayed unchanged.
        let (width, height) = (333u32, 101u32);
        let mut dib = vec![0; 40];
        dib[0] = 40;
        dib[4..8].copy_from_slice(&width.to_le_bytes());
        dib[8..12].copy_from_slice(&height.to_le_bytes());
        dib[12] = 1;
        dib[14] = 32;
        dib.extend((0..width * height * 4).map(|i| (i.wrapping_mul(31) >> 3) as u8));
        let capture = image::dib_to_png(&dib).unwrap();
        // Two hops: host 2 to this PC, then this PC to host 1.
        let first = republish(&capture.png_bytes);
        let second = republish(&first.png_bytes);
        assert_eq!(digest(&first), digest(&capture));
        assert_eq!(digest(&second), digest(&capture));

        // Snipping tools and browsers add metadata, and some leave bytes after IEND.
        let mut decorated = Vec::new();
        let mut encoder = png::Encoder::new(&mut decorated, 2, 1);
        encoder.set_color(png::ColorType::Rgba);
        encoder
            .add_text_chunk("Software".into(), "Snipping Tool".into())
            .unwrap();
        let mut writer = encoder.write_header().unwrap();
        writer
            .write_chunk(png::chunk::iCCP, b"sRGB\0\0not a deflate stream")
            .unwrap();
        writer
            .write_chunk(png::chunk::gAMA, &45455u32.to_be_bytes())
            .unwrap();
        writer
            .write_image_data(&[1, 2, 3, 255, 4, 5, 6, 128])
            .unwrap();
        writer.finish().unwrap();
        let mut padded = decorated.clone();
        padded.extend_from_slice(b"trailing bytes");
        let copied = image::verified_png(padded).unwrap();
        assert_eq!(copied.png_bytes, decorated);
        assert_eq!(digest(&republish(&copied.png_bytes)), digest(&copied));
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
            assert_eq!(decode_text(text.encode_utf16().chain([0])).unwrap(), text);
            text.push('x');
            assert!(validate_text(&text).is_err());
            assert!(decode_text(text.encode_utf16().chain([0])).is_err());
        }
        assert!(decode_text([0xd800, 0].into_iter()).is_err());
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
    fn an_image_counts_when_the_text_next_to_it_cannot_be_read() {
        let image = || {
            Ok(Some(ClipboardImageData {
                width: 1,
                height: 1,
                png_bytes: vec![1],
            }))
        };
        let bad = || Err(InputError::Clipboard("oversized".into()));
        for text in [bad(), Ok(None), Ok(Some(String::new()))] {
            let read = text_or_image(text, image).unwrap();
            assert!(matches!(read, Some(ClipboardPayload::Image(_))));
        }
        let unused = || panic!("the image was read although there is text");
        let read = text_or_image(Ok(Some("text".into())), unused).unwrap();
        assert_eq!(read, Some(ClipboardPayload::Text("text".into())));
        // Without an image, what was wrong with the text is still reported.
        let error = text_or_image(bad(), || Ok(None)).unwrap_err();
        assert_eq!(error.to_string(), "clipboard error: oversized");
        assert!(text_or_image(Ok(None), || Ok(None)).unwrap().is_none());
        let busy = text_or_image(bad(), || Err(InputError::ClipboardBusy));
        assert!(busy.unwrap_err().is_busy_error());
    }

    #[test]
    fn memory_refusal_cannot_be_masked_by_an_alternate_clipboard_format() {
        use windows::Win32::Foundation::E_OUTOFMEMORY;

        let failed = || clipboard_error(Error::from_hresult(E_OUTOFMEMORY));
        assert!(matches!(
            text_or_image(Err(failed()), || panic!("read another format")),
            Err(InputError::ClipboardMemory)
        ));
        for during_fetch in [true, false] {
            let result = read_image_with_fallback(
                |fmt| {
                    assert_eq!(fmt, ImageFormat::Png);
                    if during_fetch {
                        Err(failed())
                    } else {
                        Ok(Some(()))
                    }
                },
                |_, ()| Err(failed()),
            );
            assert!(matches!(result, Err(InputError::ClipboardMemory)));
        }
    }

    #[test]
    fn image_read_falls_back_from_corrupt_png_through_dibv5_to_dib() {
        let sample = |tag: u8| ClipboardImageData {
            width: 1,
            height: 1,
            png_bytes: vec![tag],
        };

        // 1. Corrupt PNG falls back to CF_DIBV5.
        let img = read_image_with_fallback(
            |fmt| match fmt {
                ImageFormat::Png => Ok(Some(b"not-a-png".to_vec())),
                ImageFormat::MimePng => Ok(None),
                ImageFormat::DibV5 => Ok(Some(b"dibv5-ok".to_vec())),
                ImageFormat::Dib => panic!("should stop after DIBV5 succeeds"),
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

        // 2. Oversized/invalid PNG + corrupt CF_DIBV5 falls back to CF_DIB.
        let img = read_image_with_fallback(
            |fmt| match fmt {
                ImageFormat::Png => Err(InputError::Clipboard("invalid length".into())),
                ImageFormat::MimePng => Ok(None),
                ImageFormat::DibV5 => Ok(Some(b"bad-v5".to_vec())),
                ImageFormat::Dib => Ok(Some(b"dib-ok".to_vec())),
            },
            |fmt, bytes| match fmt {
                ImageFormat::Dib if bytes == b"dib-ok" => Ok(sample(8)),
                _ => Err(InputError::Clipboard("decode failed".into())),
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(img.png_bytes, [8]);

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
            read_image_with_fallback::<Vec<u8>>(|_| Ok(None), |_, _| unreachable!())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn encode_utf16_nul_bytes_matches_utf16le_with_terminator() {
        for text in ["", "hello\r\nworld", "한글 클립보드", "a🦀b"] {
            let mut actual = vec![0xffu8; utf16_nul_byte_len(text)];
            encode_utf16_nul_bytes(text, &mut actual);
            let expected: Vec<u8> = text
                .encode_utf16()
                .chain([0])
                .flat_map(u16::to_le_bytes)
                .collect();
            assert_eq!(actual, expected);
        }
    }
}

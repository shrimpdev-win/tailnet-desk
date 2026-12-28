//! Send only one file picked by the host user on an already-authorized auxiliary connection.
//! The viewer supplies a transfer ID only. Paths never cross this module's wire boundary.
use super::super::session::write_wire_message;
use super::{
    check_handle_not_reparse, random_hex_128, read_packet, validate_local_path, FileActor,
    FileError, STREAM_IDLE,
};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    future::Future,
    io::{Read, Seek},
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Component, Path, PathBuf, Prefix},
    time::Duration,
};
use tailnet_desk_protocol::{
    decode_wire_message, encode_file_chunk, sanitize_transfer_filename, WireMessage,
    FILE_CHUNK_SIZE, MAX_FILE_TRANSFER_BYTES,
};
use tailnet_desk_tailnet::TailnetTlsStream;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{mpsc, oneshot, Semaphore, SemaphorePermit},
    task::spawn_blocking,
    time::timeout,
};
use windows::{
    core::PCWSTR,
    Win32::{
        Foundation::{ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION, HANDLE, WIN32_ERROR},
        Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY},
        Storage::FileSystem::{
            GetDriveTypeW, GetFileType, FILE_ATTRIBUTE_OFFLINE,
            FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_RECALL_ON_OPEN,
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE, FILE_TYPE_DISK,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    },
};
use zeroize::Zeroizing;

const PICKER_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_REPLY: usize = 8192;
const CANCELLED: &str = "Cancelled";
const BUSY: &str = "File transfer busy";
const NO_USER: &str = "File receive user unavailable";
const NO_PICKER: &str = "Host file picker unavailable";
const NO_FILE: &str = "Host file unavailable";
// Why this file cannot be sent. The viewer knows exactly these. No path and no system error
// ever goes along with them.
const TOO_LARGE: &str = "Host file too large";
const IN_USE: &str = "Host file in use";
const NOT_LOCAL: &str = "Host file not local";
const ONLINE_ONLY: &str = "Host file online only";
const NO_STREAM: &str = "File stream unavailable";
static PICKER: Semaphore = Semaphore::const_new(1);

enum Access {
    Console(FileActor),
    Local,
}

impl Access {
    // Never suspend an async task while the thread is impersonating a user.
    fn run<T>(&self, work: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        match self {
            Self::Console(actor) => actor
                .with_context(|| work().map_err(FileError::from))
                .map_err(|e| e.reason),
            Self::Local => work(),
        }
    }
}

type Selection = Result<Option<(Access, PathBuf)>, &'static str>;

pub(crate) async fn serve_service_selection<Check: Future<Output = bool>>(
    stream: TailnetTlsStream,
    transfer_id: String,
    permitted: impl Fn() -> Check,
) -> Result<(), String> {
    serve(
        stream,
        transfer_id,
        &PICKER,
        PICKER_TIMEOUT,
        permitted,
        |permit| async move {
            let actor = spawn_blocking(FileActor::query_active_console_user)
                .await
                .map_err(|_| NO_USER)?
                .map_err(|_| NO_USER)?;
            let token = match &actor {
                FileActor::ConsoleUser(token) => token.clone(),
                #[cfg(test)]
                FileActor::CurrentProcessForTest(_) => return Err(NO_USER),
            };
            let choice = crate::user_picker::pick_as_user(token)
                .await
                .map_err(|_| NO_PICKER)?;
            drop(permit);
            Ok(choice.map(|path| (Access::Console(actor), path)))
        },
    )
    .await
}

fn local_user() -> Result<(), &'static str> {
    let mut token = HANDLE::default();
    let mut elevation = TOKEN_ELEVATION::default();
    let mut len = 0;
    // SAFETY: The process token is query-only and owned immediately on success.
    // The output buffer and length have the exact requested size.
    unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).map_err(|_| NO_USER)?;
        let _owned = OwnedHandle::from_raw_handle(token.0);
        GetTokenInformation(
            token,
            TokenElevation,
            Some((&raw mut elevation).cast()),
            size_of_val(&elevation) as u32,
            &mut len,
        )
        .map_err(|_| NO_USER)?;
    }
    if len as usize != size_of_val(&elevation)
        || elevation.TokenIsElevated != 0
        || crate::is_elevated_admin_or_system()
    {
        return Err(NO_USER);
    }
    Ok(())
}

/// The caller must recheck the connected viewer, including current tag policy,
/// each time the selection or the file contents are about to leave this host.
pub async fn serve_local_selection<Check: Future<Output = bool>>(
    stream: TailnetTlsStream,
    transfer_id: String,
    permitted: impl Fn() -> Check,
) -> Result<(), String> {
    serve(
        stream,
        transfer_id,
        &PICKER,
        PICKER_TIMEOUT,
        permitted,
        |permit| async move {
            let _permit = permit;
            local_user()?;
            crate::user_picker::pick_local_async()
                .await
                .map(|path| path.map(|p| (Access::Local, p)))
                .map_err(|_| NO_PICKER)
        },
    )
    .await
}

fn check_source(attributes: u32, size: u64) -> Result<(), &'static str> {
    let unavailable = FILE_ATTRIBUTE_OFFLINE.0
        | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.0
        | FILE_ATTRIBUTE_RECALL_ON_OPEN.0;
    if attributes & unavailable != 0 {
        return Err(ONLINE_ONLY);
    }
    if size > MAX_FILE_TRANSFER_BYTES {
        return Err(TOO_LARGE);
    }
    Ok(())
}

/// What may be told about a source that cannot be read. Everything else stays here.
fn told(reason: &str) -> &'static str {
    [TOO_LARGE, IN_USE, NOT_LOCAL, ONLINE_ONLY]
        .into_iter()
        .find(|known| *known == reason)
        .unwrap_or(NO_FILE)
}

fn read_failure(error: std::io::Error) -> &'static str {
    let code = error.raw_os_error().map(|code| WIN32_ERROR(code as u32));
    match code {
        Some(ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION) => IN_USE,
        _ => NO_FILE,
    }
}

fn open_source(path: &Path) -> Result<(File, String, u64), String> {
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return Err(NO_FILE.into());
    };
    let letter = match prefix.kind() {
        Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => letter,
        Prefix::UNC(..) | Prefix::VerbatimUNC(..) => return Err(NOT_LOCAL.into()),
        _ => return Err(NO_FILE.into()),
    };
    validate_local_path(path).map_err(|e| e.reason)?;
    let root = [letter.into(), b':'.into(), b'\\'.into(), 0];
    // SAFETY: The drive root ends with a slash and a terminating NUL.
    let drive = unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) };
    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;
    const DRIVE_REMOTE: u32 = 4;
    match drive {
        DRIVE_REMOVABLE | DRIVE_FIXED => {}
        DRIVE_REMOTE => return Err(NOT_LOCAL.into()),
        _ => return Err(NO_FILE.into()),
    }
    let name = path.file_name().and_then(|s| s.to_str()).ok_or(NO_FILE)?;
    let name = sanitize_transfer_filename(name).map_err(|_| NO_FILE)?;

    // Walk from the root down. No directory can be replaced during the open.
    let mut parents: Vec<_> = path.parent().ok_or(NO_FILE)?.ancestors().collect();
    parents.reverse();
    let mut locks = Vec::with_capacity(parents.len());
    for parent in parents {
        let dir = OpenOptions::new()
            .access_mode(FILE_TRAVERSE.0 | FILE_READ_ATTRIBUTES.0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0 | FILE_FLAG_BACKUP_SEMANTICS.0)
            .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0)
            .open(parent)
            .map_err(|_| NO_FILE)?;
        check_handle_not_reparse(&dir).map_err(|e| e.reason)?;
        if !dir.metadata().map_err(|_| NO_FILE)?.is_dir() {
            return Err(NO_FILE.into());
        }
        locks.push(dir);
    }
    // Deny modification and replacement. Both passes use this exact handle.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .share_mode(FILE_SHARE_READ.0)
        .open(path)
        .map_err(read_failure)?;
    let meta = file.metadata().map_err(|_| NO_FILE)?;
    // First, because a file that is only online can be a reparse point too.
    check_source(meta.file_attributes(), meta.len())?;
    check_handle_not_reparse(&file).map_err(|e| e.reason)?;
    // SAFETY: The borrowed handle is live for the duration of the query.
    if unsafe { GetFileType(HANDLE(file.as_raw_handle())) } != FILE_TYPE_DISK || !meta.is_file() {
        return Err(NO_FILE.into());
    }
    Ok((file, name, meta.len()))
}

struct Source {
    access: Access,
    file: File,
    name: String,
    size: u64,
    sha256: String,
}

async fn prepare(access: Access, path: PathBuf) -> Result<Source, &'static str> {
    // A dropped session closes the receiver, even if a disk task is already running.
    let (cancel, _live) = oneshot::channel::<()>();
    spawn_blocking(move || {
        let (file, name, size, sha256) = access.run(|| {
            if cancel.is_closed() {
                return Err(CANCELLED.into());
            }
            let (mut file, name, size) = open_source(&path)?;
            let mut buf = Zeroizing::new(vec![0u8; FILE_CHUNK_SIZE]);
            let mut hasher = Sha256::new();
            let mut remaining = size;
            while remaining > 0 {
                if cancel.is_closed() {
                    return Err(CANCELLED.into());
                }
                let n = remaining.min(FILE_CHUNK_SIZE as u64) as usize;
                file.read_exact(&mut buf[..n]).map_err(read_failure)?;
                hasher.update(&buf[..n]);
                remaining -= n as u64;
            }
            file.rewind().map_err(|_| NO_FILE)?;
            Ok((file, name, size, format!("{:x}", hasher.finalize())))
        })?;
        Ok::<_, String>(Source {
            access,
            file,
            name,
            size,
            sha256,
        })
    })
    .await
    .map_err(|_| NO_FILE)?
    .map_err(|reason| told(&reason))
}

async fn send_contents(
    writer: &mut (impl AsyncWrite + Unpin),
    access: Access,
    mut file: File,
    size: u64,
) -> Result<(), &'static str> {
    // Bound read-ahead. Closing the receiver releases a blocked producer and
    // prevents it from reading the rest of the file after cancellation.
    let (tx, mut rx) = mpsc::channel(1);
    let worker = spawn_blocking(move || {
        access.run(|| {
            let mut buf = Zeroizing::new(vec![0u8; FILE_CHUNK_SIZE]);
            let mut offset = 0;
            while offset < size {
                if tx.is_closed() {
                    return Err(CANCELLED.into());
                }
                let n = (size - offset).min(FILE_CHUNK_SIZE as u64) as usize;
                file.read_exact(&mut buf[..n]).map_err(|_| NO_FILE)?;
                let chunk = encode_file_chunk(offset, &buf[..n]).map_err(|_| NO_FILE)?;
                tx.blocking_send(Zeroizing::new(chunk))
                    .map_err(|_| CANCELLED)?;
                offset += n as u64;
            }
            Ok(())
        })
    });
    while let Some(packet) = rx.recv().await {
        timeout(STREAM_IDLE, writer.write_all(&packet))
            .await
            .map_err(|_| NO_STREAM)?
            .map_err(|_| NO_STREAM)?;
    }
    worker.await.map_err(|_| NO_FILE)?.map_err(|_| NO_FILE)?;
    timeout(STREAM_IDLE, writer.flush())
        .await
        .map_err(|_| NO_STREAM)?
        .map_err(|_| NO_STREAM)
}

async fn cancel(
    writer: &mut (impl AsyncWrite + Unpin),
    transfer_id: String,
    reason: &'static str,
) -> Result<(), String> {
    write_wire_message(
        writer,
        WireMessage::FileCancel {
            transfer_id,
            reason: reason.into(),
        },
    )
    .await?;
    Err(reason.into())
}

async fn serve<'a, Pick: Future<Output = Selection>, Check: Future<Output = bool>>(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    transfer_id: String,
    gate: &'a Semaphore,
    wait: Duration,
    permitted: impl Fn() -> Check,
    pick: impl FnOnce(SemaphorePermit<'a>) -> Pick,
) -> Result<(), String> {
    if !(1..=128).contains(&transfer_id.len()) || !transfer_id.bytes().all(|b| b.is_ascii_graphic())
    {
        return Err("Invalid transfer ID".into());
    }
    let (mut reader, mut writer) = tokio::io::split(stream);
    let Ok(permit) = gate.try_acquire() else {
        return cancel(&mut writer, transfer_id, BUSY).await;
    };
    let prepare_choice = async {
        let (access, path) = timeout(wait, pick(permit))
            .await
            .map_err(|_| NO_PICKER)??
            .ok_or(CANCELLED)?;
        // The dialog and hashing can both outlive the original tag proof.
        // Recheck before revealing even a failure specific to the chosen file.
        let source = prepare(access, path).await;
        if !permitted().await {
            return Err(CANCELLED);
        }
        source
    };
    let mut byte = [0u8; 1];
    // Before the offer and after acceptance, cancellation or EOF is the only
    // legitimate incoming data. A pre-sent acceptance must never authorize reads.
    let result = tokio::select! {
        biased;
        _ = reader.read(&mut byte) => return Err(CANCELLED.into()),
        result = prepare_choice => result,
    };
    let Source {
        access,
        file,
        size,
        name,
        sha256,
    } = match result {
        Ok(source) => source,
        Err(reason) => return cancel(&mut writer, transfer_id, reason).await,
    };
    write_wire_message(
        &mut writer,
        WireMessage::FileOffer {
            transfer_id: transfer_id.clone(),
            file_name: name,
            size_bytes: size,
            sha256_hex: sha256,
            token: format!("{}{}", random_hex_128(), random_hex_128()),
            copy_path_to_clipboard: false,
        },
    )
    .await?;
    let reply = timeout(STREAM_IDLE, read_packet(&mut reader, MAX_REPLY))
        .await
        .map_err(|_| NO_STREAM)??;
    match decode_wire_message(&reply) {
        Ok((
            WireMessage::FileAccept {
                transfer_id: id,
                accepted: true,
                ..
            },
            n,
        )) if id == transfer_id && n == reply.len() => {}
        _ => return Err(CANCELLED.into()),
    }
    // The viewer can publish an empty file as soon as it accepts the offer.
    // There is no body left to authorize and a late cancel would contradict it.
    if size == 0 {
        return Ok(());
    }
    // Acceptance is a separate wait. Do not start the read-ahead worker until
    // the viewer has been authorized again, and keep watching for cancellation.
    let send = async {
        if !permitted().await {
            return Err(CANCELLED);
        }
        send_contents(&mut writer, access, file, size).await
    };
    let result = tokio::select! {
        biased;
        _ = reader.read(&mut byte) => return Err(CANCELLED.into()),
        result = send => result,
    };
    match result {
        Err(reason @ (NO_FILE | CANCELLED)) => cancel(&mut writer, transfer_id, reason).await,
        other => other.map_err(String::from),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, sync::Arc};
    use tailnet_desk_protocol::decode_file_chunk;
    use tokio::io::{duplex, DuplexStream};

    const ID: &str = "host-selection-7";

    struct Sample(PathBuf);
    impl Sample {
        fn new(data: &[u8]) -> Self {
            let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
                .ancestors()
                .nth(2)
                .unwrap()
                .join("target")
                .join(format!("pick-{}", random_hex_128()));
            fs::create_dir_all(&dir).unwrap();
            let path = dir.join("보고서 2.txt");
            fs::write(&path, data).unwrap();
            Self(path)
        }
        fn choice(&self) -> Selection {
            Ok(Some((
                Access::Console(FileActor::CurrentProcessForTest(
                    self.0.parent().unwrap().to_owned(),
                )),
                self.0.clone(),
            )))
        }
    }
    impl Drop for Sample {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
            let _ = fs::remove_dir(self.0.parent().unwrap());
        }
    }

    async fn message(peer: &mut DuplexStream) -> WireMessage {
        let packet = read_packet(peer, MAX_REPLY).await.unwrap();
        decode_wire_message(&packet).unwrap().0
    }

    async fn accept(peer: &mut DuplexStream, id: &str, accepted: bool) {
        write_wire_message(
            peer,
            WireMessage::FileAccept {
                transfer_id: id.into(),
                accepted,
                reason: None,
                saved_name: None,
                diag: None,
            },
        )
        .await
        .unwrap();
    }

    async fn unrestricted() -> bool {
        true
    }

    async fn selected(stream: DuplexStream, choice: Selection) -> Result<(), String> {
        let gate = Semaphore::new(1);
        serve(
            stream,
            ID.into(),
            &gate,
            PICKER_TIMEOUT,
            unrestricted,
            |_| async { choice },
        )
        .await
    }

    #[tokio::test]
    async fn only_basename_is_offered_then_exact_hash_and_chunks_including_empty() {
        let mut tokens = Vec::new();
        for n in [0, 2 * FILE_CHUNK_SIZE + 19] {
            let data: Vec<_> = (0..n).map(|i| (i % 239) as u8).collect();
            let sample = Sample::new(&data);
            let (host, mut peer) = duplex(4096);
            let check = async {
                let WireMessage::FileOffer {
                    transfer_id,
                    file_name,
                    size_bytes,
                    sha256_hex,
                    token,
                    ..
                } = message(&mut peer).await
                else {
                    panic!("expected offer")
                };
                assert_eq!(transfer_id, ID);
                assert_eq!(file_name, "보고서 2.txt");
                assert_eq!(size_bytes, n as u64);
                assert_eq!(sha256_hex, format!("{:x}", Sha256::digest(&data)));
                assert_eq!(token.len(), 64);
                assert!(token.bytes().all(|c| c.is_ascii_hexdigit()));
                assert!(!tokens.contains(&token));
                tokens.push(token);
                assert!(OpenOptions::new().write(true).open(&sample.0).is_err());
                accept(&mut peer, ID, true).await;
                let mut received = Vec::new();
                while received.len() < n {
                    let frame = read_packet(&mut peer, FILE_CHUNK_SIZE + 8).await.unwrap();
                    let (offset, chunk, used) = decode_file_chunk(&frame).unwrap();
                    assert_eq!(used, frame.len());
                    assert_eq!(offset, received.len() as u64);
                    assert_eq!(chunk.len(), (n - received.len()).min(FILE_CHUNK_SIZE));
                    received.extend(chunk);
                }
                assert!(received == data);
                assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
            };
            let (result, ()) = tokio::join!(selected(host, sample.choice()), check);
            result.unwrap();
        }
    }

    #[tokio::test]
    async fn pre_sent_acceptance_cannot_trigger_the_picker() {
        let gate = Semaphore::new(1);
        let (host, mut peer) = duplex(4096);
        accept(&mut peer, ID, true).await;
        let result = serve(
            host,
            ID.into(),
            &gate,
            PICKER_TIMEOUT,
            unrestricted,
            |_| async { panic!("unrequested approval") },
        )
        .await;
        assert_eq!(result.unwrap_err(), CANCELLED);
        assert_eq!(gate.available_permits(), 1);
    }

    #[tokio::test]
    async fn no_file_data_before_matching_acceptance_or_after_refusal() {
        let sample = Sample::new(b"withhold");
        for (id, accepted) in [("different", true), (ID, false)] {
            let (host, mut peer) = duplex(4096);
            let check = async {
                assert!(matches!(
                    message(&mut peer).await,
                    WireMessage::FileOffer { .. }
                ));
                assert!(timeout(Duration::from_millis(10), peer.read(&mut [0]))
                    .await
                    .is_err());
                accept(&mut peer, id, accepted).await;
                assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
            };
            let (result, ()) = tokio::join!(selected(host, sample.choice()), check);
            assert_eq!(result.unwrap_err(), CANCELLED);
        }
    }

    async fn check_cancel(peer: &mut DuplexStream, expected: &str) {
        let WireMessage::FileCancel {
            transfer_id,
            reason,
        } = message(peer).await
        else {
            panic!("expected cancellation")
        };
        assert_eq!(transfer_id, ID);
        assert_eq!(reason, expected);
        assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn an_accepted_empty_selection_is_complete_even_if_permission_changes() {
        let sample = Sample::new(b"");
        let allowed = std::cell::Cell::new(true);
        let gate = Semaphore::new(1);
        let (host, mut peer) = duplex(4096);
        let sending = serve(
            host,
            ID.into(),
            &gate,
            PICKER_TIMEOUT,
            || std::future::ready(allowed.get()),
            |_| async { sample.choice() },
        );
        let viewer = async {
            assert!(matches!(
                message(&mut peer).await,
                WireMessage::FileOffer { size_bytes: 0, .. }
            ));
            allowed.set(false);
            accept(&mut peer, ID, true).await;
            assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
        };
        let (result, ()) = tokio::join!(sending, viewer);
        result.unwrap();
        assert!(OpenOptions::new().write(true).open(&sample.0).is_ok());
    }

    #[tokio::test]
    async fn lost_picker_permission_withholds_the_offer_or_the_accepted_contents() {
        let sample = Sample::new(b"private contents");
        for during_picker in [true, false] {
            let allowed = std::cell::Cell::new(true);
            let gate = Semaphore::new(1);
            let (host, mut peer) = duplex(4096);
            let sending = serve(
                host,
                ID.into(),
                &gate,
                PICKER_TIMEOUT,
                || std::future::ready(allowed.get()),
                |_| async {
                    if during_picker {
                        allowed.set(false);
                    }
                    sample.choice()
                },
            );
            let viewer = async {
                if !during_picker {
                    assert!(matches!(
                        message(&mut peer).await,
                        WireMessage::FileOffer { .. }
                    ));
                    allowed.set(false);
                    accept(&mut peer, ID, true).await;
                }
                check_cancel(&mut peer, CANCELLED).await;
            };
            let (result, ()) = tokio::join!(sending, viewer);
            assert_eq!(result.unwrap_err(), CANCELLED);
            assert_eq!(gate.available_permits(), 1);
            assert!(OpenOptions::new().write(true).open(&sample.0).is_ok());
        }
    }

    #[tokio::test]
    async fn cancelled_unavailable_and_impersonation_failures_send_only_safe_reasons() {
        let sample = Sample::new(b"never send this");
        // A file handle is not a token. Impersonation must fail closed, even
        // though the test process itself has full access to the selected path.
        let bad_token = Arc::new(File::open(&sample.0).unwrap().into());
        let denied = Ok(Some((
            Access::Console(FileActor::ConsoleUser(bad_token)),
            sample.0.clone(),
        )));
        let missing = Ok(Some((
            Access::Local,
            sample.0.with_file_name("private.txt"),
        )));
        // The way from the picker on. Only the last step refuses it, so the reason is told.
        let remote = crate::user_picker::selected_path(r"\\peer\share\private.txt".into());
        for (choice, expected) in [
            (Ok(None), CANCELLED),
            (Err(NO_USER), NO_USER),
            (Err(NO_PICKER), NO_PICKER),
            (denied, NO_FILE),
            (missing, NO_FILE),
            (
                remote
                    .map(|path| Some((Access::Local, path)))
                    .map_err(|_| NO_PICKER),
                NOT_LOCAL,
            ),
        ] {
            let (host, mut peer) = duplex(4096);
            let (result, ()) =
                tokio::join!(selected(host, choice), check_cancel(&mut peer, expected));
            assert_eq!(result.unwrap_err(), expected);
        }
    }

    #[tokio::test]
    async fn the_viewer_learns_why_the_file_cannot_be_sent() {
        let sample = Sample::new(b"in use");
        let too_large = sample.0.with_file_name("large.bin");
        // Only the size counts. A sparse file takes no space.
        let large = File::create(&too_large).unwrap();
        make_sparse(&large);
        large.set_len(MAX_FILE_TRANSFER_BYTES + 1).unwrap();
        drop(large);
        let offline = sample.0.with_file_name("offline.txt");
        fs::write(&offline, b"online").unwrap();
        set_offline(&offline);
        let _writer = OpenOptions::new().append(true).open(&sample.0).unwrap();
        for (path, expected) in [
            (&sample.0, IN_USE),
            (&too_large, TOO_LARGE),
            (&offline, ONLINE_ONLY),
        ] {
            let (host, mut peer) = duplex(4096);
            let choice = Ok(Some((Access::Local, path.clone())));
            let (result, ()) =
                tokio::join!(selected(host, choice), check_cancel(&mut peer, expected));
            assert_eq!(result.unwrap_err(), expected);
        }
        fs::remove_file(too_large).unwrap();
        fs::remove_file(offline).unwrap();
        // Nothing else gets out.
        for reason in [
            "",
            "Reparse point rejected",
            r"Host file in use: C:\private.txt",
        ] {
            assert_eq!(told(reason), NO_FILE);
        }
    }

    fn make_sparse(file: &File) {
        use windows::Win32::System::IO::DeviceIoControl;
        const FSCTL_SET_SPARSE: u32 = 0x0009_00c4;
        let handle = HANDLE(file.as_raw_handle());
        let mut bytes = 0;
        // SAFETY: The handle is live, and this control has no buffers.
        unsafe {
            DeviceIoControl(
                handle,
                FSCTL_SET_SPARSE,
                None,
                0,
                None,
                0,
                Some(&mut bytes),
                None,
            )
        }
        .unwrap();
    }

    fn set_offline(path: &Path) {
        use std::os::windows::ffi::OsStrExt;
        use windows::Win32::Storage::FileSystem::SetFileAttributesW;
        let wide: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: The path is NUL-terminated and outlives the call.
        unsafe { SetFileAttributesW(PCWSTR(wide.as_ptr()), FILE_ATTRIBUTE_OFFLINE) }.unwrap();
    }

    #[tokio::test]
    async fn busy_or_stalled_picker_is_bounded_and_cannot_offer_a_file() {
        for (slots, expected) in [(0, BUSY), (1, NO_PICKER)] {
            let gate = Semaphore::new(slots);
            let (host, mut peer) = duplex(4096);
            let result = serve(
                host,
                ID.into(),
                &gate,
                Duration::from_millis(10),
                unrestricted,
                |permit| async move {
                    assert_eq!(slots, 1);
                    let _permit = permit;
                    std::future::pending::<Selection>().await
                },
            );
            let (result, ()) = tokio::join!(result, check_cancel(&mut peer, expected));
            assert_eq!(result.unwrap_err(), expected);
            assert_eq!(gate.available_permits(), slots);
        }
    }

    #[tokio::test]
    async fn auxiliary_cancellation_drops_a_pending_dialog_or_backpressured_reader() {
        let gate = Semaphore::new(1);
        let (host, mut peer) = duplex(1024);
        let (started, ready) = oneshot::channel();
        let pending = serve(
            host,
            ID.into(),
            &gate,
            PICKER_TIMEOUT,
            unrestricted,
            |permit| async move {
                let _permit = permit;
                started.send(()).unwrap();
                std::future::pending::<Selection>().await
            },
        );
        let stop = async {
            ready.await.unwrap();
            cancel(&mut peer, ID.into(), CANCELLED).await.unwrap_err();
            assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
        };
        let (result, ()) = tokio::join!(pending, stop);
        assert_eq!(result.unwrap_err(), CANCELLED);
        assert_eq!(gate.available_permits(), 1);
        let sample = Sample::new(&vec![3; FILE_CHUNK_SIZE * 6]);
        let (host, mut peer) = duplex(1024);
        let stop = async {
            assert!(matches!(
                message(&mut peer).await,
                WireMessage::FileOffer { .. }
            ));
            accept(&mut peer, ID, true).await;
            peer.read_exact(&mut [0]).await.unwrap();
            cancel(&mut peer, ID.into(), CANCELLED).await.unwrap_err();
        };
        let (result, ()) = tokio::join!(selected(host, sample.choice()), stop);
        assert_eq!(result.unwrap_err(), CANCELLED);
        timeout(Duration::from_secs(3), async {
            while OpenOptions::new().write(true).open(&sample.0).is_err() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    #[test]
    fn invalid_sources_and_active_writers_are_rejected() {
        assert!(check_source(0, MAX_FILE_TRANSFER_BYTES).is_ok());
        assert_eq!(check_source(0, MAX_FILE_TRANSFER_BYTES + 1), Err(TOO_LARGE));
        for online in [
            FILE_ATTRIBUTE_OFFLINE,
            FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
            FILE_ATTRIBUTE_RECALL_ON_OPEN,
        ] {
            assert_eq!(check_source(online.0, 1), Err(ONLINE_ONLY));
        }
        for p in [
            r"relative.txt",
            r"\\peer\share\file",
            r"\\?\UNC\peer\share\file",
            r"\\.\NUL",
            r"C:\private.txt:stream",
            r"C:\..\private.txt",
        ] {
            assert!(open_source(Path::new(p)).is_err());
        }
        let sample = Sample::new(b"locked");
        assert!(open_source(sample.0.parent().unwrap()).is_err());
        let _writer = OpenOptions::new().write(true).open(&sample.0).unwrap();
        assert!(open_source(&sample.0).is_err());
    }
}

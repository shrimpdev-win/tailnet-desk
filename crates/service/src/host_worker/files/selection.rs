//! Send only one file picked by the host user on an already-authorized auxiliary connection.
//! The viewer supplies a transfer ID only. Paths never cross this module's wire boundary.
use super::super::session::write_wire_message;
use super::{
    check_handle_not_reparse, random_hex_128, read_packet, validate_local_path, FileActor,
    STREAM_IDLE,
};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    future::Future,
    io::{Read, Seek},
    os::windows::{
        fs::OpenOptionsExt,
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
        Foundation::HANDLE,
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
            Self::Console(actor) => actor.with_context(work),
            Self::Local => work(),
        }
    }
}

type Selection = Result<Option<(Access, PathBuf)>, &'static str>;

pub(crate) async fn serve_service_selection(
    stream: TailnetTlsStream,
    transfer_id: String,
) -> Result<(), String> {
    serve(
        stream,
        transfer_id,
        &PICKER,
        PICKER_TIMEOUT,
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

pub async fn serve_local_selection(
    stream: TailnetTlsStream,
    transfer_id: String,
) -> Result<(), String> {
    serve(
        stream,
        transfer_id,
        &PICKER,
        PICKER_TIMEOUT,
        |permit| async move {
            let (cancel, _live) = oneshot::channel::<()>();
            spawn_blocking(move || {
                // Dropping the join handle does not close a native modal dialog.
                // Keep the permit in this thread until the dialog actually exits.
                let _permit = permit;
                local_user()?;
                if cancel.is_closed() {
                    return Err(CANCELLED);
                }
                crate::user_picker::pick_local()
                    .map(|path| path.map(|p| (Access::Local, p)))
                    .map_err(|_| NO_PICKER)
            })
            .await
            .map_err(|_| NO_PICKER)?
        },
    )
    .await
}

fn allowed_source(attributes: u32, size: u64) -> bool {
    let unavailable = FILE_ATTRIBUTE_OFFLINE.0
        | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.0
        | FILE_ATTRIBUTE_RECALL_ON_OPEN.0;
    attributes & unavailable == 0 && size <= MAX_FILE_TRANSFER_BYTES
}

fn open_source(path: &Path) -> Result<(File, String, u64), String> {
    validate_local_path(path)?;
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return Err(NO_FILE.into());
    };
    let (Prefix::Disk(letter) | Prefix::VerbatimDisk(letter)) = prefix.kind() else {
        return Err(NO_FILE.into());
    };
    let root = [letter.into(), b':'.into(), b'\\'.into(), 0];
    // SAFETY: The drive root ends with a slash and a terminating NUL.
    let drive = unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) };
    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;
    if !matches!(drive, DRIVE_REMOVABLE | DRIVE_FIXED) {
        return Err(NO_FILE.into());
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
        check_handle_not_reparse(&dir)?;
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
        .map_err(|_| NO_FILE)?;
    let info = check_handle_not_reparse(&file)?;
    let meta = file.metadata().map_err(|_| NO_FILE)?;
    // SAFETY: The borrowed handle is live for the duration of the query.
    if unsafe { GetFileType(HANDLE(file.as_raw_handle())) } != FILE_TYPE_DISK
        || !allowed_source(info.dwFileAttributes, meta.len())
        || !meta.is_file()
    {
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
                file.read_exact(&mut buf[..n]).map_err(|_| NO_FILE)?;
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
    .map_err(|_| NO_FILE)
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

async fn serve<'a, Pick: Future<Output = Selection>>(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    transfer_id: String,
    gate: &'a Semaphore,
    wait: Duration,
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
        prepare(access, path).await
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
    let result = tokio::select! {
        biased;
        _ = reader.read(&mut byte) => return Err(CANCELLED.into()),
        result = send_contents(&mut writer, access, file, size) => result,
    };
    match result {
        Err(NO_FILE) => cancel(&mut writer, transfer_id, NO_FILE).await,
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
            },
        )
        .await
        .unwrap();
    }

    async fn selected(stream: DuplexStream, choice: Selection) -> Result<(), String> {
        let gate = Semaphore::new(1);
        serve(stream, ID.into(), &gate, PICKER_TIMEOUT, |_| async {
            choice
        })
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
        let result = serve(host, ID.into(), &gate, PICKER_TIMEOUT, |_| async {
            panic!("unrequested approval")
        })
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
        for (choice, expected) in [
            (Ok(None), CANCELLED),
            (Err(NO_USER), NO_USER),
            (Err(NO_PICKER), NO_PICKER),
            (denied, NO_FILE),
            (missing, NO_FILE),
        ] {
            let (host, mut peer) = duplex(4096);
            let (result, ()) =
                tokio::join!(selected(host, choice), check_cancel(&mut peer, expected));
            assert_eq!(result.unwrap_err(), expected);
        }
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
        assert!(allowed_source(0, MAX_FILE_TRANSFER_BYTES));
        assert!(!allowed_source(0, MAX_FILE_TRANSFER_BYTES + 1));
        assert!(!allowed_source(FILE_ATTRIBUTE_OFFLINE.0, 1));
        assert!(!allowed_source(FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.0, 1));
        assert!(!allowed_source(FILE_ATTRIBUTE_RECALL_ON_OPEN.0, 1));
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

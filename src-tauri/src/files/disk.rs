//! Keep directory handles open without delete sharing through publication.
mod leftovers;
mod motw;
mod policy;
pub(super) use leftovers::start as remove_leftovers;
pub(super) use policy::{known_folder, Root, UNAVAILABLE};

use crate::state::R;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Write},
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
};
use tailnet_desk_protocol::{sanitize_transfer_filename, MAX_FILE_TRANSFER_BYTES};
use tailnet_desk_service::{numbered_file_name, partial_files};
use windows::core::PCWSTR;
use windows::Win32::{
    Foundation::HANDLE,
    Storage::FileSystem::{
        FileRenameInfo, GetDriveTypeW, SetFileInformationByHandle, DELETE,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_GENERIC_WRITE, FILE_READ_ATTRIBUTES, FILE_RENAME_INFO, FILE_SHARE_READ,
        FILE_SHARE_WRITE, FILE_TRAVERSE,
    },
};

fn is_link(metadata: &fs::Metadata) -> bool {
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
}

fn local_path(path: &Path) -> R<()> {
    let mut parts = path.components();
    if !matches!(parts.next(), Some(Component::Prefix(p)) if matches!(p.kind(), std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_)))
        || parts.next() != Some(Component::RootDir)
        || !parts.all(
            |item| matches!(item, Component::Normal(name) if !name.to_string_lossy().contains(':')),
        )
    {
        return Err("Local file path required".into());
    }
    Ok(())
}

fn lock_directory(path: &Path) -> R<File> {
    lock_existing_directory(path)?.ok_or_else(|| "Cannot open directory".into())
}

fn lock_existing_directory(path: &Path) -> R<Option<File>> {
    let file = match OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0 | FILE_TRAVERSE.0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
        .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("Cannot open directory".into()),
    };
    let meta = file.metadata().map_err(|_| "Cannot inspect directory")?;
    if !meta.is_dir() || is_link(&meta) {
        return Err("Directory links are not allowed".into());
    }
    Ok(Some(file))
}

fn lock_tree(path: &Path) -> R<Vec<File>> {
    lock_existing_tree(path)?.ok_or_else(|| "Cannot open directory".into())
}

fn lock_existing_tree(path: &Path) -> R<Option<Vec<File>>> {
    local_path(path)?;
    let mut parents: Vec<_> = path.ancestors().collect();
    parents.reverse();
    parents.into_iter().map(lock_existing_directory).collect()
}

// Keep every directory and the optional file pinned until Explorer or the
// clipboard bridge has consumed the path. No missing directory is recreated.
pub(super) struct RevealTarget {
    pub path: PathBuf,
    pub select: bool,
    _locks: Vec<File>,
}

pub(super) fn recheck(path: &Path, downloads: Option<&Root>) -> R<RevealTarget> {
    local_path(path)?;
    let parent = path.parent().ok_or("Missing parent directory")?;
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("Invalid file name")?;
    sanitize_transfer_filename(name).map_err(|_| "Unsafe file name")?;
    let mut locks = match downloads {
        Some(root) if parent == root.path => root.recheck()?,
        Some(_) => return Err("Download outside destination folder".into()),
        None => lock_tree(parent)?,
    };
    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0 | FILE_FLAG_BACKUP_SEMANTICS.0)
        .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0)
        .open(path);
    match file {
        Ok(file) => {
            let info = file
                .metadata()
                .map_err(|_| "Cannot inspect transfer file")?;
            if !info.is_file() || is_link(&info) {
                return Err("Unsafe transfer file".into());
            }
            locks.push(file);
            if let Some(root) = downloads {
                let root = fs::canonicalize(&root.path)
                    .map_err(|_| "Cannot validate download directory")?;
                let file = fs::canonicalize(path).map_err(|_| "Cannot validate download")?;
                if file.parent() != Some(root.as_path()) {
                    return Err("Download outside destination folder".into());
                }
            }
            Ok(RevealTarget {
                path: path.to_owned(),
                select: true,
                _locks: locks,
            })
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(RevealTarget {
            path: parent.to_owned(),
            select: false,
            _locks: locks,
        }),
        Err(_) => Err("Cannot inspect transfer file".into()),
    }
}

fn source_drive(path: &Path, drive_type: impl FnOnce(&[u16; 4]) -> u32) -> R<()> {
    local_path(path)?;
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return Err("Local file path required".into());
    };
    let letter = match prefix.kind() {
        std::path::Prefix::Disk(c) | std::path::Prefix::VerbatimDisk(c) => c,
        _ => return Err("Local file path required".into()),
    };
    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;
    match drive_type(&[letter.into(), b':'.into(), b'\\'.into(), 0]) {
        DRIVE_FIXED | DRIVE_REMOVABLE => Ok(()),
        _ => Err("Local file path required".into()),
    }
}

fn local_source(path: &Path) -> R<()> {
    // SAFETY: The drive root includes the trailing slash and NUL terminator.
    source_drive(path, |root| unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) })
}

pub(super) fn source(path: &Path) -> R<(File, String, u64)> {
    local_source(path)?;
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("Invalid file name")?;
    let name = sanitize_transfer_filename(name).map_err(|_| "Unsafe file name")?;
    let _locks = lock_tree(path.parent().ok_or("Missing parent")?)?;
    // Hold one read-only handle for both passes. Deny replacement or modification.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .share_mode(FILE_SHARE_READ.0)
        .open(path)
        .map_err(|_| "Cannot open dropped file")?;
    let meta = file.metadata().map_err(|_| "Cannot inspect dropped file")?;
    if !meta.is_file() || is_link(&meta) || meta.len() > MAX_FILE_TRANSFER_BYTES {
        return Err("Expected a regular file up to 10 GiB".into());
    }
    Ok((file, name, meta.len()))
}

pub(super) struct Downloads {
    pub root: Root,
    _locks: Vec<File>,
}

impl Downloads {
    pub(super) fn for_receiver(custom: Option<&Path>, service: bool) -> R<Self> {
        if service && custom.is_none() {
            return Self::service_inbox(known_folder(
                &windows::Win32::UI::Shell::FOLDERID_Downloads,
            )?);
        }
        Self::open_configured(custom)
    }

    pub fn open_configured(custom: Option<&Path>) -> R<Self> {
        if let Some(path) = custom {
            return Self::existing(path);
        }
        let profile = std::env::var_os("USERPROFILE").ok_or(UNAVAILABLE)?;
        Self::under(PathBuf::from(profile))
    }

    fn existing(path: &Path) -> R<Self> {
        Self::if_present(path)?.ok_or_else(|| UNAVAILABLE.into())
    }

    pub(super) fn if_present(path: &Path) -> R<Option<Self>> {
        Ok(Root::if_present(path)?.map(|(root, locks)| Self {
            root,
            _locks: locks,
        }))
    }

    pub(super) fn under(path: PathBuf) -> R<Self> {
        Self::create_under(path, &["Downloads", "TailnetDesk"])
    }

    pub(super) fn service_inbox(path: PathBuf) -> R<Self> {
        if path.parent().is_none() {
            let target = path.join("TailnetDesk");
            let _volume = policy::pin_service_drive(&target)?;
            Self::create_directory(&target)?;
            return Self::existing(&target);
        }
        if matches!(fs::symlink_metadata(&path), Err(e) if e.kind() == ErrorKind::NotFound) {
            let _parent = policy::pin_service_parent(&path)?;
            Self::create_directory(&path)?;
            return Self::create_under(path, &["TailnetDesk"]);
        }
        Self::create_under(path, &["TailnetDesk"])
    }

    fn create_directory(path: &Path) -> R<()> {
        match fs::create_dir(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(()),
            Err(_) => Err("Cannot create downloads directory".into()),
        }
    }

    fn create_under(mut path: PathBuf, parts: &[&str]) -> R<Self> {
        let (_, mut locks) = Root::open(&path)?;
        for part in parts {
            path.push(part);
            Self::create_directory(&path)?;
            locks.push(lock_directory(&path)?);
        }
        Self::existing(&path)
    }

    fn available(&self, original: &str) -> R<String> {
        let safe = sanitize_transfer_filename(original).map_err(|_| "Unsafe file name")?;
        let path = Path::new(&safe);
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or("Invalid file name")?;
        let ext = &safe[stem.len()..];
        for n in 0..=9999 {
            let candidate = if n == 0 {
                safe.clone()
            } else {
                let candidate = numbered_file_name(stem, ext, n);
                sanitize_transfer_filename(&candidate).map_err(|_| "Invalid collision name")?
            };
            match fs::symlink_metadata(self.root.path.join(&candidate)) {
                Ok(_) => continue,
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(candidate),
                Err(_) => return Err("Cannot inspect destination".into()),
            }
        }
        Err("Too many files with this name".into())
    }
}

pub(super) struct Partial {
    dir: Downloads,
    note: Option<leftovers::Note>,
    #[cfg(test)]
    path: PathBuf,
    file: Option<File>,
    hash: Sha256,
    written: u64,
    expected: u64,
    published: bool,
}

impl Partial {
    pub fn root(&self) -> &Root {
        &self.dir.root
    }

    pub fn create(dir: Downloads, name: &str, expected: u64) -> R<(Self, String)> {
        Self::create_noted(dir, name, expected, leftovers::journal())
    }

    fn create_noted(
        dir: Downloads,
        name: &str,
        expected: u64,
        journal: Option<Arc<leftovers::Journal>>,
    ) -> R<(Self, String)> {
        if expected > MAX_FILE_TRANSFER_BYTES {
            return Err("File too large".into());
        }
        let saved = dir.available(name)?;
        let path = dir.root.path.join(format!("{}.part", super::random_hex()));
        let file = OpenOptions::new()
            .write(true)
            .access_mode(FILE_GENERIC_WRITE.0 | FILE_READ_ATTRIBUTES.0 | DELETE.0)
            .create_new(true)
            .share_mode(0)
            .attributes(partial_files::UNTOUCHED)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(&path)
            .map_err(|_| UNAVAILABLE)?;
        let note = journal.and_then(|journal| journal.note(&path, &file));
        Ok((
            Self {
                dir,
                note,
                #[cfg(test)]
                path,
                file: Some(file),
                hash: Sha256::new(),
                written: 0,
                expected,
                published: false,
            },
            saved,
        ))
    }

    pub fn append(&mut self, offset: u64, data: &[u8]) -> R<()> {
        if data.is_empty()
            || offset != self.written
            || data.len() as u64 > self.expected - self.written
        {
            return Err("Invalid file chunk".into());
        }
        self.file
            .as_mut()
            .ok_or("File closed")?
            .write_all(data)
            .map_err(|_| "Cannot write download")?;
        self.hash.update(data);
        self.written += data.len() as u64;
        Ok(())
    }

    pub fn verify(&self, expected_hash: &str) -> R<()> {
        let actual = format!("{:x}", self.hash.clone().finalize());
        if self.written != self.expected || !actual.eq_ignore_ascii_case(expected_hash) {
            return Err("File size or SHA-256 mismatch".into());
        }
        self.file
            .as_ref()
            .ok_or("File closed")?
            .sync_all()
            .map_err(|_| "Cannot flush download".into())
    }

    pub fn publish(mut self, name: &str, begin_commit: impl FnOnce() -> R<()>) -> R<String> {
        // A pair of simultaneous transfers can both have offered the original
        // name. Serialize the final choice, and still reject external races.
        static PUBLISH: Mutex<()> = Mutex::new(());
        let _guard = PUBLISH.lock().map_err(|_| "Downloads unavailable")?;
        let saved = self.dir.available(name)?;
        let dest = self.dir.root.path.join(&saved);
        let file = self.file.as_ref().ok_or("File closed")?;
        // The root is always a plain drive path. Without this prefix the rename refuses a
        // path of more than 259 characters.
        let wide: Vec<u16> = r"\\?\"
            .encode_utf16()
            .chain(dest.as_os_str().encode_wide())
            .collect();
        let name_len = wide.len() * size_of::<u16>();
        let size = size_of::<FILE_RENAME_INFO>() + name_len;
        // Preserve the alignment of the variable-length Win32 record. The zeroed
        // fields use an absolute path and prohibit replacing an existing file.
        let mut record =
            vec![FILE_RENAME_INFO::default(); size.div_ceil(size_of::<FILE_RENAME_INFO>())];
        record[0].FileNameLength = name_len as u32;
        let base = record.as_mut_ptr().cast::<u8>();
        self.dir.root.check_partial(file)?;
        partial_files::complete(file).map_err(|_| "Cannot write download")?;
        motw::write_zone_identifier(file)?;
        // Waiting for the lock and searching for a free name remain cancellable.
        begin_commit()?;
        // SAFETY: The buffer includes room for the UTF-16 suffix and terminator.
        // The exclusive, verified file and the record both outlive this call.
        unsafe {
            let target = base
                .add(std::mem::offset_of!(FILE_RENAME_INFO, FileName))
                .cast::<u16>();
            std::ptr::copy_nonoverlapping(wide.as_ptr(), target, wide.len());
            target.add(wide.len()).write(0);
            // A refusal here would delete the complete, verified file.
            crate::storage::while_busy(|| {
                SetFileInformationByHandle(
                    HANDLE(file.as_raw_handle()),
                    FileRenameInfo,
                    base.cast(),
                    size as u32,
                )
            })
        }
        .map_err(|_| "Cannot publish download")?;
        self.published = true;
        Ok(saved)
    }
}

impl Drop for Partial {
    fn drop(&mut self) {
        if !self.published {
            let file = self.file.take();
            let left = file.is_some_and(|file| partial_files::delete(&file).is_err());
            // Once the handle is closed, the path or the file can belong to somebody else. The
            // next start looks at that before it removes the file.
            if let Some(note) = &mut self.note {
                note.left = left;
            }
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::files::random_hex;

    pub struct Profile(pub PathBuf);
    impl Profile {
        pub fn new() -> Self {
            let path = std::env::temp_dir().join(format!("tnd-files-{}", random_hex()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn downloads(&self) -> Downloads {
            Downloads::under(self.0.clone()).unwrap()
        }
    }
    impl Drop for Profile {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn download_directory_cannot_be_renamed_while_pinned() {
        let home = Profile::new();
        let downloads = home.downloads();
        let path = downloads.root.path.clone();
        let moved = home.0.join("moved");
        assert!(fs::rename(&path, &moved).is_err());
        drop(downloads);
        fs::rename(&path, &moved).unwrap();
    }

    #[test]
    fn service_drive_guard_only_pins_the_parent_of_the_dedicated_folder() {
        let home = Profile::new();
        let drive = home.0.ancestors().last().unwrap();
        // Only lock the volume of the temporary test fixture. Do not inspect
        // or create a real folder immediately below it.
        let target = drive.join("TailnetDesk");
        assert!(policy::pin_service_drive(&target).is_ok());
        assert!(policy::pin_service_drive(&drive.join("other")).is_err());
        assert!(policy::pin_service_drive(&home.0.join("TailnetDesk")).is_err());
        assert!(Root::open(drive).is_err());
        assert!(Downloads::open_configured(Some(drive)).is_err());
    }

    #[test]
    fn source_rejects_mapped_network_and_unknown_drives_before_open() {
        for kind in 0..=6 {
            let result = source_drive(Path::new(r"Z:\drop.txt"), |root| {
                assert_eq!(*root, [90, 58, 92, 0]);
                kind
            });
            assert_eq!(result.is_ok(), matches!(kind, 2 | 3));
        }
    }

    #[test]
    fn upload_requires_a_stable_handle() {
        let home = Profile::new();
        let path = home.0.join("open.txt");
        fs::write(&path, b"data").unwrap();
        let writer = OpenOptions::new()
            .write(true)
            .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0)
            .open(&path)
            .unwrap();
        assert!(source(&path).is_err());
        drop(writer);
        assert!(source(&path).is_ok());
    }

    #[test]
    fn refuses_paths_devices_streams_and_oversized_offers() {
        let home = Profile::new();
        for name in [
            "../outside",
            r"..\outside",
            r"C:\foo",
            "CON.txt",
            "doc.txt:stream",
            "doc.",
        ] {
            assert!(Partial::create(home.downloads(), name, 1).is_err());
        }
        assert!(Partial::create(home.downloads(), "x.txt", MAX_FILE_TRANSFER_BYTES + 1).is_err());
        assert!(source(&home.0).is_err());
        assert!(local_path(Path::new(r"\\server\share\x")).is_err());
        assert!(local_path(Path::new(r"C:\file:stream")).is_err());
        assert!(local_path(Path::new(r"C:\a\..\b")).is_err());
    }

    #[tokio::test]
    async fn full_and_short_chunks_publish_only_after_hash_verification() {
        use tailnet_desk_protocol::{encode_file_chunk, FILE_CHUNK_SIZE};
        use tokio::io::AsyncWriteExt;
        let home = Profile::new();
        let mut payload = vec![42u8; FILE_CHUNK_SIZE];
        payload.extend_from_slice(b"last partial chunk");
        let (mut partial, name) =
            Partial::create(home.downloads(), "transfer.bin", payload.len() as u64).unwrap();
        let destination = partial.dir.root.path.join(&name);
        let (mut tx, mut rx) = tokio::io::duplex(4096);
        let sender = async {
            for (i, data) in payload.chunks(FILE_CHUNK_SIZE).enumerate() {
                let packet = encode_file_chunk((i * FILE_CHUNK_SIZE) as u64, data).unwrap();
                tx.write_all(&packet).await.unwrap();
            }
        };
        let receiver = async {
            let mut offset = 0;
            for _ in 0..2 {
                let remaining = payload.len() as u64 - offset;
                let chunk = crate::files::read_chunk(&mut rx, None, offset, remaining)
                    .await
                    .unwrap();
                partial.append(chunk.offset, chunk.bytes()).unwrap();
                offset += chunk.bytes().len() as u64;
                assert!(!destination.exists());
            }
        };
        tokio::join!(sender, receiver);
        partial
            .verify(&format!("{:x}", Sha256::digest(&payload)))
            .unwrap();
        partial.publish(&name, || Ok(())).unwrap();
        assert_eq!(fs::read(destination).unwrap(), payload);
    }

    #[test]
    fn sha256_and_collisions_preserve_both_files() {
        let home = Profile::new();
        let (mut partial, saved) = Partial::create(home.downloads(), "파일.bin", 3).unwrap();
        let dir = partial.dir.root.path.clone();
        assert_eq!(saved, "파일.bin");
        fs::write(dir.join(&saved), b"first").unwrap();
        partial.append(0, b"ab").unwrap();
        partial.append(2, b"c").unwrap();
        partial
            .verify("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
            .unwrap();
        let second = partial.publish(&saved, || Ok(())).unwrap();
        assert_eq!(second, "파일 (1).bin");
        assert_eq!(fs::read(dir.join(saved)).unwrap(), b"first");
        assert_eq!(fs::read(dir.join(&second)).unwrap(), b"abc");
        assert_eq!(source(&dir.join(second)).unwrap().2, 3);
    }

    #[test]
    fn a_taken_name_with_a_very_long_extension_still_gets_a_number() {
        let home = Profile::new();
        let long = |stem: &str, ch: &str, count| format!("{stem}.{}", ch.repeat(count));
        for name in [
            long("a", "x", 198),
            long("보고서", "x", 196),
            // Two UTF-16 units each, so this one is at the other limit.
            long("😀", "😀", 126),
            // The cut must not leave a space at the end.
            format!("a.{} {}", "x".repeat(192), "y".repeat(5)),
            // An ordinary extension stays whole, and only the stem gets shorter.
            format!("{}.txt", "b".repeat(196)),
        ] {
            let dir = home.downloads();
            let folder = dir.root.path.clone();
            assert_eq!(dir.available(&name).unwrap(), name);
            fs::write(folder.join(&name), b"first").unwrap();
            let (partial, saved) = Partial::create(dir, &name, 0).unwrap();
            assert_ne!(saved, name);
            let (stem, rest) = saved.split_once(" (1)").unwrap();
            assert!(!stem.is_empty() && name.starts_with(stem), "{saved}");
            assert!(rest.starts_with('.') && name.contains(rest), "{saved}");
            assert_eq!(saved.ends_with(".txt"), name.ends_with(".txt"));
            assert_eq!(partial.publish(&name, || Ok(())).unwrap(), saved);
            assert_eq!(fs::read(folder.join(&name)).unwrap(), b"first");
        }
        assert_eq!(numbered_file_name("파일", ".bin", 12), "파일 (12).bin");
        assert_eq!(numbered_file_name(".hidden", "", 1), ".hidden (1)");
    }

    #[test]
    fn failed_hash_wrong_offset_and_cancellation_remove_part() {
        let home = Profile::new();
        let (mut partial, _) = Partial::create(home.downloads(), "download", 2).unwrap();
        assert!(partial.append(1, b"a").is_err());
        assert!(partial.append(0, b"abc").is_err());
        assert!(partial.append(0, b"").is_err());
        partial.append(0, b"ab").unwrap();
        assert!(partial.verify(&"0".repeat(64)).is_err());
        let path = partial.path.clone();
        assert!(path.exists());
        drop(partial);
        assert!(gone(&path));
        let (partial, _) = Partial::create(home.downloads(), "cancelled", 100).unwrap();
        let path = partial.path.clone();
        drop(partial);
        assert!(gone(&path));
    }

    /// A deleted file keeps its name until every program has closed it. A file
    /// that was never deleted still fails the test.
    pub(super) fn gone(path: &Path) -> bool {
        (0..100).any(|_| {
            let gone = fs::symlink_metadata(path)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound);
            if !gone {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            gone
        })
    }

    #[test]
    fn a_received_file_survives_a_folder_that_is_busy_for_a_moment() {
        use crate::storage::refused;
        let home = Profile::new();
        let received = || {
            let (mut partial, _) = Partial::create(home.downloads(), "report.txt", 4).unwrap();
            partial.append(0, b"data").unwrap();
            partial
                .verify(&format!("{:x}", Sha256::digest(b"data")))
                .unwrap();
            partial
        };
        // Without write sharing nobody else can add a name to the folder.
        let hold = |folder: &Path| {
            OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ.0)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
                .open(folder)
                .unwrap()
        };
        let partial = received();
        let folder = partial.dir.root.path.clone();
        let other = hold(&folder);
        refused::then(move || drop(other));
        assert_eq!(
            partial.publish("report.txt", || Ok(())).unwrap(),
            "report.txt"
        );
        assert!(!refused::is_waiting());
        assert_eq!(fs::read(folder.join("report.txt")).unwrap(), b"data");

        // It does not wait forever, and a failure still leaves nothing behind.
        let partial = received();
        let part = partial.path.clone();
        let other = hold(&folder);
        assert!(partial.publish("report.txt", || Ok(())).is_err());
        drop(other);
        assert!(gone(&part));
        assert!(!folder.join("report (1).txt").exists());
    }

    #[test]
    fn empty_download_is_verified_and_published() {
        let home = Profile::new();
        let (partial, name) = Partial::create(home.downloads(), "empty", 0).unwrap();
        partial
            .verify(&format!("{:x}", Sha256::digest([])))
            .unwrap();
        assert_eq!(partial.publish(&name, || Ok(())).unwrap(), "empty");
        assert_eq!(
            fs::metadata(home.downloads().root.path.join(name))
                .unwrap()
                .len(),
            0
        );
    }

    #[test]
    fn cancellation_at_commit_preserves_destination_and_cleans_up() {
        let home = Profile::new();
        let (partial, name) = Partial::create(home.downloads(), "report.txt", 0).unwrap();
        let dir = partial.dir.root.path.clone();
        fs::write(dir.join(&name), b"existing").unwrap();
        let path = partial.path.clone();
        assert!(partial.publish(&name, || Err("Cancelled".into())).is_err());
        assert!(gone(&path));
        assert_eq!(fs::read(dir.join(&name)).unwrap(), b"existing");
        assert!(!dir.join("report (1).txt").exists());
    }

    #[test]
    fn service_inbox_creates_only_the_missing_downloads_leaf_under_a_pinned_parent() {
        let home = Profile::new();
        let base = home.0.join("사용자 다운로드");
        let missing = home.0.join("missing").join("Downloads");
        assert!(Downloads::service_inbox(missing.clone()).is_err());
        assert!(!missing.parent().unwrap().exists());
        let dir = Downloads::service_inbox(base.clone()).unwrap();
        assert_eq!(dir.root.path, base.join("TailnetDesk"));
        assert!(dir.root.path.is_dir());
        assert!(Downloads::service_inbox(base).is_ok());
    }

    #[test]
    fn download_directory_cannot_be_a_file_or_link() {
        let home = Profile::new();
        let path = home.0.join("Downloads");
        fs::write(&path, []).unwrap();
        assert!(Downloads::under(home.0.clone()).is_err());
        fs::remove_file(&path).unwrap();
        let other = Profile::new();
        match std::os::windows::fs::symlink_dir(&other.0, &path) {
            Ok(()) => {
                assert!(Downloads::under(home.0.clone()).is_err());
                assert!(!other.0.join("TailnetDesk").exists());
            }
            // Windows may require developer mode or SeCreateSymbolicLinkPrivilege.
            Err(e) if e.raw_os_error() == Some(1314) || e.kind() == ErrorKind::PermissionDenied => {
            }
            Err(e) => panic!("Cannot create link fixture: {e}"),
        }
    }

    #[test]
    fn reveal_rechecks_download_boundary_type_and_deletion() {
        let home = Profile::new();
        let dir = home.downloads();
        let file = dir.root.path.join("report (1).txt");
        fs::write(&file, b"report").unwrap();
        let selected = recheck(&file, Some(&dir.root)).unwrap();
        assert!(selected.select);
        assert_eq!(selected.path, file);
        drop(selected);
        assert!(recheck(&file, Some(&Root::open(&home.0).unwrap().0)).is_err());
        assert!(recheck(&dir.root.path.join(r"..\escape.txt"), None).is_err());
        fs::remove_file(&file).unwrap();
        let parent = recheck(&file, Some(&dir.root)).unwrap();
        assert!(!parent.select);
        assert_eq!(parent.path, dir.root.path);
        drop(parent);
        fs::create_dir(&file).unwrap();
        assert!(recheck(&file, None).is_err());
        assert!(recheck(&dir.root.path.join(r"missing\missing.txt"), None).is_err());
    }

    #[test]
    fn custom_root_survives_a_setting_change_but_not_path_replacement() {
        let home = Profile::new();
        let a = home.0.join("수신 A");
        let b = home.0.join("수신 B");
        assert!(Downloads::open_configured(Some(&a)).is_err());
        assert!(!a.exists());
        fs::create_dir(&a).unwrap();
        fs::create_dir(&b).unwrap();
        let before = Downloads::open_configured(Some(&a)).unwrap();
        before.root.probe().unwrap();
        assert_eq!(fs::read_dir(&a).unwrap().count(), 0);
        let root = before.root.clone();
        let (partial, name) = Partial::create(before, "report.txt", 0).unwrap();
        let after = Downloads::open_configured(Some(&b)).unwrap();
        partial
            .verify(&format!("{:x}", Sha256::digest([])))
            .unwrap();
        partial.publish(&name, || Ok(())).unwrap();
        assert!(recheck(&a.join(&name), Some(&root)).unwrap().select);
        assert!(recheck(&a.join(&name), Some(&after.root)).is_err());
        assert!(!b.join(&name).exists());
        fs::rename(&a, home.0.join("original")).unwrap();
        fs::create_dir(&a).unwrap();
        assert!(recheck(&a.join(&name), Some(&root)).is_err());
    }

    #[test]
    fn reveal_refuses_replaced_file_or_parent_symlink() {
        let home = Profile::new();
        let target = Profile::new();
        let secret = target.0.join("secret.txt");
        fs::write(&secret, b"private").unwrap();
        let path = home.0.join("file.txt");
        match std::os::windows::fs::symlink_file(&secret, &path) {
            Ok(()) => {
                assert!(recheck(&path, None).is_err());
                let link = home.0.join("subdir");
                std::os::windows::fs::symlink_dir(&target.0, &link).unwrap();
                assert!(recheck(&link.join("secret.txt"), None).is_err());
            }
            Err(e) if e.raw_os_error() == Some(1314) || e.kind() == ErrorKind::PermissionDenied => {
            }
            Err(e) => panic!("Cannot create link fixture: {e}"),
        }
    }

    #[test]
    fn published_files_carry_mark_of_the_web_zone_identifier_atomically() {
        let home = Profile::new();
        let cases: &[(&str, &[u8])] = &[
            ("setup.exe", b"MZ-payload"),
            ("empty.lnk", b""),
            ("보고서.docx", b"office-doc"),
        ];
        for &(name, payload) in cases {
            let (mut partial, _) =
                Partial::create(home.downloads(), name, payload.len() as u64).unwrap();
            let dir = partial.dir.root.path.clone();
            if !payload.is_empty() {
                partial.append(0, payload).unwrap();
            }
            partial
                .verify(&format!("{:x}", Sha256::digest(payload)))
                .unwrap();
            let saved = partial.publish(name, || Ok(())).unwrap();
            let published = dir.join(&saved);
            assert_eq!(fs::read(&published).unwrap(), payload);
            assert_eq!(
                motw::tests::read_zone_identifier(&published).unwrap(),
                motw::ZONE_IDENTIFIER_DATA
            );
        }

        // Collision-numbered and >260-char paths also retain MOTW across rename.
        let (mut dup, _) = Partial::create(home.downloads(), "setup.exe", 4).unwrap();
        let dir = dup.dir.root.path.clone();
        dup.append(0, b"dup!").unwrap();
        dup.verify(&format!("{:x}", Sha256::digest(b"dup!")))
            .unwrap();
        let saved_dup = dup.publish("setup.exe", || Ok(())).unwrap();
        assert_eq!(saved_dup, "setup (1).exe");
        assert_eq!(
            motw::tests::read_zone_identifier(&dir.join(&saved_dup)).unwrap(),
            motw::ZONE_IDENTIFIER_DATA
        );

        let long_name = format!("{}.exe", "m".repeat(196));
        let (mut long_part, _) = Partial::create(home.downloads(), &long_name, 3).unwrap();
        long_part.append(0, b"lng").unwrap();
        long_part
            .verify(&format!("{:x}", Sha256::digest(b"lng")))
            .unwrap();
        let saved_long = long_part.publish(&long_name, || Ok(())).unwrap();
        assert_eq!(
            motw::tests::read_zone_identifier(&dir.join(&saved_long)).unwrap(),
            motw::ZONE_IDENTIFIER_DATA
        );
    }
}

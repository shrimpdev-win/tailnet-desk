//! Only the local viewer's Received tab can request this machine's inbox.
//! Neither command takes a path or sends anything over the session transport.
use super::{blocking, disk, explorer, interactive, AppState, Downloads, State, WebviewWindow, R};
use serde::Serialize;
use std::{
    collections::BTreeSet,
    fs::{self, OpenOptions},
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::PathBuf,
};
use tailnet_desk_protocol::{sanitize_transfer_filename, WireMessage, MAX_FILE_TRANSFER_BYTES};
use tokio::sync::mpsc;
use windows::Win32::{
    Foundation::HANDLE,
    Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY,
        FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_ATTRIBUTE_SYSTEM, FILE_ATTRIBUTE_TEMPORARY, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
    },
    UI::Shell::FOLDERID_Downloads,
};

const LIMIT: usize = 20;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReceivedFile {
    name: String,
    size_bytes: u64,
}

#[derive(Serialize)]
pub(crate) struct Inbox {
    files: Vec<ReceivedFile>,
    custom: bool,
}

#[derive(PartialEq)]
enum Location {
    // These match disk::Downloads and host_worker::files::VerifiedDownloads.
    Profile(PathBuf),
    Service(PathBuf),
    Custom(PathBuf),
}

impl Location {
    fn path(&self) -> PathBuf {
        match self {
            Self::Profile(base) => base.join("Downloads").join("TailnetDesk"),
            Self::Service(base) => base.join("TailnetDesk"),
            Self::Custom(path) => path.clone(),
        }
    }

    // Only the explicit folder button may create the default download folder.
    fn open(&self) -> R<Downloads> {
        if let Some(dir) = Downloads::if_present(&self.path())? {
            return Ok(dir);
        }
        match self {
            Self::Profile(base) => Downloads::under(base.clone()),
            Self::Service(base) => Downloads::service_inbox(base.clone()),
            Self::Custom(_) => Err(disk::UNAVAILABLE.into()),
        }
    }

    fn list(&self, state: &AppState) -> R<Inbox> {
        let custom = matches!(self, Self::Custom(_));
        let mut files: Vec<ReceivedFile> = Vec::new();
        if let Some(dir) = Downloads::if_present(&self.path())? {
            let known = state
                .transfers
                .0
                .lock()
                .map_err(|_| disk::UNAVAILABLE)?
                .history
                .received_in(&dir.root);
            if custom {
                // A user-selected directory can contain unrelated data. Never enumerate it.
                for (name, size_bytes) in known {
                    if !files.iter().any(|f| f.name == name)
                        && inspect(&dir, &name).is_some_and(|(_, size)| size == size_bytes)
                    {
                        files.push(ReceivedFile { name, size_bytes });
                        if files.len() == LIMIT {
                            break;
                        }
                    }
                }
            } else {
                files = recent(&dir, &known)?;
            }
        }
        Ok(Inbox { files, custom })
    }
}

// The Downloads guard pins the entire validated directory tree. Inspect only
// metadata on a direct child without following links or opening file contents.
fn inspect(dir: &Downloads, name: &str) -> Option<(u64, u64)> {
    let name = sanitize_transfer_filename(name).ok()?;
    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(dir.root.path.join(name))
        .ok()?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: The handle and the output buffer remain live through the call.
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }.ok()?;
    let skip = FILE_ATTRIBUTE_DIRECTORY
        | FILE_ATTRIBUTE_HIDDEN
        | FILE_ATTRIBUTE_OFFLINE
        | FILE_ATTRIBUTE_REPARSE_POINT
        | FILE_ATTRIBUTE_SYSTEM
        | FILE_ATTRIBUTE_TEMPORARY;
    if info.nNumberOfLinks != 1 || info.dwFileAttributes & skip.0 != 0 {
        return None;
    }
    let time = info.ftLastWriteTime;
    let modified = (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
    let size = (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow);
    (size <= MAX_FILE_TRANSFER_BYTES).then_some((modified, size))
}

// Both receivers use a random 128-bit hex name; the local write probe uses
// the same stem with .tmp. These suffixes alone are valid transfer names.
pub(super) fn staging_name(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(stem, ext)| {
        stem.len() == 32
            && stem.bytes().all(|b| b.is_ascii_hexdigit())
            && (ext.eq_ignore_ascii_case("part") || ext.eq_ignore_ascii_case("tmp"))
    })
}

fn recent(dir: &Downloads, known: &[(String, u64)]) -> R<Vec<ReceivedFile>> {
    // Keep at most LIMIT candidates, even in a very large inbox. A directory
    // entry's cached timestamp can only skip work; the handle decides inclusion.
    let mut newest = BTreeSet::<(u64, String, u64)>::new();
    for entry in fs::read_dir(&dir.root.path).map_err(|_| disk::UNAVAILABLE)? {
        let entry = entry.map_err(|_| disk::UNAVAILABLE)?;
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file()
            || (newest.len() == LIMIT && meta.last_write_time() < newest.first().unwrap().0)
        {
            continue;
        }
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if let Some((modified, size)) = inspect(dir, &name) {
            if staging_name(&name)
                && !known
                    .iter()
                    .any(|(saved, bytes)| *saved == name && *bytes == size)
            {
                continue;
            }
            newest.insert((modified, name, size));
            if newest.len() > LIMIT {
                newest.pop_first();
            }
        }
    }
    Ok(newest
        .into_iter()
        .rev()
        .map(|(_, name, size_bytes)| ReceivedFile { name, size_bytes })
        .collect())
}

struct Access {
    location: Location,
    sender: mpsc::Sender<WireMessage>,
}

impl Access {
    // Access is local and read-only with respect to the remote connection.
    // A view-only viewer may inspect its own PC's received files.
    fn capture(state: &AppState, label: &str, id: &str, local_desktop: bool) -> R<Self> {
        if !local_desktop || label == "main" {
            return Err(disk::UNAVAILABLE.into());
        }
        let (sender, service, custom) = {
            let inner = state.lock()?;
            inner.check_viewer(label, id)?;
            let session = inner.viewer(id)?;
            let sender = session
                .sender
                .as_ref()
                .filter(|tx| !tx.is_closed())
                .ok_or(disk::UNAVAILABLE)?;
            if session.info.state != "connected" {
                return Err(disk::UNAVAILABLE.into());
            }
            (
                sender.clone(),
                inner.service_host.is_some(),
                inner.prefs.file_receive_dir.clone(),
            )
        };
        let location = if let Some(path) = custom {
            Location::Custom(path.into())
        } else if service {
            Location::Service(disk::known_folder(&FOLDERID_Downloads)?)
        } else {
            Location::Profile(
                std::env::var_os("USERPROFILE")
                    .ok_or(disk::UNAVAILABLE)?
                    .into(),
            )
        };
        Ok(Self { location, sender })
    }

    fn recheck(&self, next: Self) -> R<()> {
        if self.sender.same_channel(&next.sender) && self.location == next.location {
            Ok(())
        } else {
            Err(disk::UNAVAILABLE.into())
        }
    }
}

#[tauri::command]
pub(crate) async fn viewer_inbox(
    window: WebviewWindow,
    state: State<'_, AppState>,
    session_id: String,
) -> R<Inbox> {
    let state = state.inner().clone();
    blocking(move || {
        let access = || Access::capture(&state, window.label(), &session_id, interactive());
        let before = access()?;
        let result = before.location.list(&state)?;
        before.recheck(access()?)?;
        Ok(result)
    })
    .await
}

#[tauri::command]
pub(crate) async fn open_viewer_inbox(
    window: WebviewWindow,
    state: State<'_, AppState>,
    session_id: String,
) -> R<bool> {
    let state = state.inner().clone();
    blocking(move || {
        let access = || Access::capture(&state, window.label(), &session_id, interactive());
        let before = access()?;
        let dir = before.location.open()?;
        before.recheck(access()?)?;
        explorer(&dir.root.path, false)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::{
        disk::tests::Profile,
        tests::{pending, sender},
    };
    use std::{
        fs::File,
        os::windows::fs::{symlink_dir, symlink_file},
        time::{Duration, UNIX_EPOCH},
    };

    #[test]
    fn listing_does_not_create_directories_and_the_open_action_is_scoped() {
        let home = Profile::new();
        let state = AppState::default();
        let desktop = Location::Profile(home.0.clone());
        let service = Location::Service(home.0.clone());
        let selected = Location::Custom(home.0.join("custom"));
        for loc in [&desktop, &service, &selected] {
            let inbox = loc.list(&state).unwrap();
            assert!(inbox.files.is_empty());
            assert!(!loc.path().exists());
        }
        assert_eq!(fs::read_dir(&home.0).unwrap().count(), 0);
        assert!(selected.open().is_err());
        assert!(!selected.path().exists());
        assert_eq!(
            desktop.open().unwrap().root.path,
            home.0.join(r"Downloads\TailnetDesk")
        );
        assert_eq!(
            service.open().unwrap().root.path,
            home.0.join("TailnetDesk")
        );
        fs::write(service.path().join("수신 문서.txt"), b"ok").unwrap();
        assert!(desktop.list(&state).unwrap().files.is_empty());
        assert_eq!(
            serde_json::to_value(service.list(&state).unwrap()).unwrap(),
            serde_json::json!({"custom": false, "files": [{"name":"수신 문서.txt","sizeBytes":2}]})
        );
    }

    #[test]
    fn newest_twenty_regular_files_only() {
        let home = Profile::new();
        let location = Location::Profile(home.0.clone());
        let dir = location.open().unwrap();
        for i in 0..25 {
            let file = File::create(dir.root.path.join(format!("file-{i}.txt"))).unwrap();
            file.set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000 + i * 10))
                .unwrap();
        }
        for name in [
            "0123456789abcdef0123456789abcdef.part",
            "0123456789abcdef0123456789abcdef.TMP",
            "bad..name",
        ] {
            fs::write(dir.root.path.join(name), b"skip").unwrap();
        }
        for (name, attr) in [
            ("hidden", FILE_ATTRIBUTE_HIDDEN),
            ("system", FILE_ATTRIBUTE_SYSTEM),
        ] {
            OpenOptions::new()
                .create_new(true)
                .write(true)
                .attributes(attr.0)
                .open(dir.root.path.join(name))
                .unwrap();
        }
        let outside = home.0.join("private.txt");
        fs::write(&outside, b"skip").unwrap();
        fs::hard_link(&outside, dir.root.path.join("outside-link")).unwrap();
        let sub = dir.root.path.join("sub");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("secret.txt"), b"skip").unwrap();
        assert!(inspect(&dir, r"..\private.txt").is_none());
        let items = recent(&dir, &[]).unwrap();
        assert_eq!(items.len(), LIMIT);
        for (i, item) in items.iter().enumerate() {
            assert_eq!(item.name, format!("file-{}.txt", 24 - i));
            assert_eq!(item.size_bytes, 0);
        }
    }

    #[test]
    fn completed_files_may_have_temporary_looking_names() {
        use sha2::{Digest, Sha256};

        let home = Profile::new();
        let loc = Location::Profile(home.0.clone());
        let custom = Location::Custom(loc.path());
        let state = AppState::default();
        let hash = format!("{:x}", Sha256::digest([]));
        let ordinary = [
            "report.tmp",
            "notes.part",
            "video.partial",
            "copy.crdownload",
        ];
        let exact = "0123456789abcdef0123456789abcdef.part";
        let dir = loc.open().unwrap();
        for name in ordinary.into_iter().chain([exact]) {
            let (partial, _) = disk::Partial::create(loc.open().unwrap(), name, 0).unwrap();
            partial.verify(&hash).unwrap();
            assert_eq!(partial.publish(name, || Ok(())).unwrap(), name);
        }
        let names = |location: &Location| {
            location
                .list(&state)
                .unwrap()
                .files
                .into_iter()
                .map(|file| file.name)
                .collect::<BTreeSet<_>>()
        };
        assert_eq!(names(&loc), BTreeSet::from(ordinary.map(String::from)));
        assert!(names(&custom).is_empty());
        for name in ordinary.into_iter().chain([exact]) {
            let mut dto = pending().dto;
            dto.state = "done";
            dto.total_bytes = 0;
            dto.saved_name = Some(name.into());
            state.transfers.0.lock().unwrap().history.push(
                dto,
                Some(loc.path().join(name)),
                Some(dir.root.clone()),
                None,
            );
        }
        let expected: BTreeSet<_> = ordinary
            .into_iter()
            .chain([exact])
            .map(String::from)
            .collect();
        assert_eq!(names(&loc), expected);
        assert_eq!(names(&custom), expected);
        fs::write(loc.path().join(exact), b"replacement").unwrap();
        assert!(!names(&loc).contains(exact));
        assert!(!names(&custom).contains(exact));
    }

    #[test]
    fn rejects_file_and_directory_links() {
        let home = Profile::new();
        let target = Profile::new();
        let outside = target.0.join("test.txt");
        fs::write(&outside, b"private").unwrap();
        let loc = Location::Service(home.0.clone());
        let dir = loc.open().unwrap();
        match symlink_file(&outside, loc.path().join("link")) {
            Ok(()) => {
                assert!(recent(&dir, &[]).unwrap().is_empty());
                let link = home.0.join("other");
                symlink_dir(&target.0, &link).unwrap();
                let other = Location::Service(link);
                assert!(other.list(&AppState::default()).is_err());
                assert!(other.open().is_err());
                assert!(!target.0.join("TailnetDesk").exists());
            }
            Err(e)
                if e.raw_os_error() == Some(1314)
                    || e.kind() == std::io::ErrorKind::PermissionDenied => {}
            Err(e) => panic!("Cannot create link fixture: {e}"),
        }
    }

    #[test]
    fn custom_folder_only_reports_completed_receipts_with_a_matching_root() {
        let home = Profile::new();
        let loc = Location::Custom(home.0.join("picked"));
        fs::create_dir(loc.path()).unwrap();
        let state = AppState::default();
        let dir = loc.open().unwrap();
        fs::write(loc.path().join("unrelated.txt"), b"ok").unwrap();
        for (name, direction, result, size) in [
            ("sent.txt", "send", "done", 2),
            ("failed.txt", "receive", "failed", 2),
            ("changed.txt", "receive", "done", 4),
            ("saved (1).txt", "receive", "done", 2),
            ("saved (1).txt", "receive", "done", 2),
        ] {
            fs::write(loc.path().join(name), b"ok").unwrap();
            let mut dto = pending().dto;
            dto.direction = direction;
            dto.state = result;
            dto.total_bytes = size;
            dto.saved_name = Some(name.into());
            state.transfers.0.lock().unwrap().history.push(
                dto,
                Some(loc.path().join(name)),
                Some(dir.root.clone()),
                None,
            );
        }
        assert_eq!(
            serde_json::to_value(loc.list(&state).unwrap()).unwrap(),
            serde_json::json!({"custom":true, "files":[{"name":"saved (1).txt","sizeBytes":2}]})
        );
        fs::remove_file(loc.path().join("saved (1).txt")).unwrap();
        assert!(loc.list(&state).unwrap().files.is_empty());
        drop(dir);
        fs::rename(loc.path(), home.0.join("old")).unwrap();
        fs::create_dir(loc.path()).unwrap();
        fs::write(loc.path().join("saved (1).txt"), b"ok").unwrap();
        assert!(loc.list(&state).unwrap().files.is_empty());
    }

    #[test]
    fn access_checks_live_owner_and_local_desktop_again_after_disk_work() {
        let (state, rx) = sender();
        let home = Profile::new();
        state.lock().unwrap().prefs.file_receive_dir = Some(home.0.to_str().unwrap().into());
        let capture = || Access::capture(&state, "viewer-w0", "viewer", true);
        for (label, id, desktop) in [
            ("viewer-w0", "viewer", false),
            ("main", "viewer", true),
            ("viewer-w1", "viewer", true),
            ("viewer-w0", "other", true),
        ] {
            assert!(Access::capture(&state, label, id, desktop).is_err());
        }
        let first = capture().unwrap();
        state
            .lock()
            .unwrap()
            .session("viewer")
            .unwrap()
            .info
            .view_only = true;
        assert!(first.recheck(capture().unwrap()).is_ok());
        state.lock().unwrap().prefs.file_receive_dir =
            Some(home.0.join("new").to_str().unwrap().into());
        assert!(first.recheck(capture().unwrap()).is_err());
        let second = capture().unwrap();
        drop(rx);
        assert!(capture().is_err());
        let (tx, _rx) = mpsc::channel(1);
        state.lock().unwrap().session("viewer").unwrap().sender = Some(tx);
        assert!(second.recheck(capture().unwrap()).is_err());
        state.lock().unwrap().session("viewer").unwrap().info.state = "reconnecting".into();
        assert!(capture().is_err());
    }
}

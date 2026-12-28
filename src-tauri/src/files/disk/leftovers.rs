//! Files that this app was still receiving when it or the PC stopped. Each one is noted
//! before its first byte, so that only files this app created itself are ever removed.
use super::{is_link, policy::identity, Root};
use crate::storage;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, ErrorKind},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
use tailnet_desk_service::partial_files::{
    self, keep_write_time, run_later, Next, Receiving, Stays, Sweeper, Told,
};
use windows::Win32::Storage::FileSystem::{
    DELETE, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_WRITE_ATTRIBUTES,
};

const FILE: &str = "partial-downloads.json";
// Far more than can be under way at once. What cannot be removed must not pile up.
const MAX_NOTES: usize = 64;
/// Another program, such as a virus scanner, holds the list for a moment only.
const TRIES: u32 = 20;
const PAUSE: Duration = Duration::from_millis(250);

/// Set at the start of the app. Without it, as in a test, nothing is noted.
static JOURNAL: OnceLock<Arc<Journal>> = OnceLock::new();

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    path: PathBuf,
    // The path alone could name a file that someone else made since then.
    volume: u64,
    id: [u8; 16],
    created: u64,
    /// The app never changes it, so with another one somebody else has written to the file.
    written: u64,
}

impl Entry {
    fn new(path: &Path, file: &File) -> Option<Self> {
        let id = identity(file).ok()?;
        let meta = file.metadata().ok()?;
        Some(Self {
            path: path.to_owned(),
            volume: id.VolumeSerialNumber,
            id: id.FileId.Identifier,
            created: meta.creation_time(),
            written: meta.last_write_time(),
        })
    }

    /// Says why, unless there is nothing left to do for this file.
    fn remove(&self) -> Result<(), Stays> {
        let name = self.path.file_name().and_then(|name| name.to_str());
        let (Some(name), Some(parent)) = (name, self.path.parent()) else {
            return Ok(());
        };
        if !name.ends_with(".part") || !super::super::inbox::staging_name(name) {
            return Ok(());
        }
        // Holds the folder and everything above it, and refuses links on the way.
        let (root, _locks) = match Root::if_present(parent) {
            Ok(Some(found)) => found,
            Ok(None) => return Ok(()),
            // The drive may be back later. The reasons are fixed texts without a path.
            Err(why) => return Err(Stays::new(why, 0)),
        };
        // A transfer that is still running shares its file with nobody.
        let file = match OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES.0 | FILE_WRITE_ATTRIBUTES.0 | DELETE.0)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(&self.path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(Stays::io("open_part", &error)),
        };
        let meta = file.metadata();
        let meta = meta.map_err(|error| Stays::io("part_meta", &error))?;
        let Some(now) = Self::new(&self.path, &file) else {
            return Err(Stays::new("part_id", 0));
        };
        let untouched = meta.file_attributes() & partial_files::UNTOUCHED != 0;
        if !meta.is_file() || is_link(&meta) || now != *self || !untouched {
            // Somebody else made it or may have written to it.
            return Ok(());
        }
        root.check_partial(&file)
            .map_err(|why| Stays::new(why, 0))?;
        partial_files::delete(&file).map_err(|error| Stays::io("mark_delete", &error))
    }
}

pub(super) struct Journal {
    path: PathBuf,
    // Transfers begin and end on several threads.
    write: Mutex<()>,
}

impl Journal {
    pub(super) fn new(dir: &Path) -> Arc<Self> {
        Arc::new(Self {
            path: dir.join(FILE),
            write: Mutex::new(()),
        })
    }

    /// A damaged list is an empty one, but not one that cannot be read right now.
    fn read(&self) -> io::Result<Vec<Entry>> {
        match fs::read(&self.path) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes).unwrap_or_default()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(error),
        }
    }

    /// Says why it did not work.
    fn change(&self, change: impl Fn(&mut Vec<Entry>)) -> Result<(), &'static str> {
        let _guard = self.write.lock().unwrap_or_else(|e| e.into_inner());
        let before = self.read().map_err(|_| "it cannot be read")?;
        let mut entries = before.clone();
        change(&mut entries);
        entries.drain(..entries.len().saturating_sub(MAX_NOTES));
        if entries == before {
            return Ok(());
        }
        let saved = serde_json::to_vec(&entries)
            .map_err(|e| e.to_string())
            .and_then(|bytes| storage::save(&self.path, &bytes));
        saved.map_err(|_| "it cannot be written")
    }

    /// Nobody waits for it. Later changes do, so the order stays while it is tried again.
    fn change_later(self: &Arc<Self>, change: impl Fn(&mut Vec<Entry>) + Send + 'static) {
        let journal = self.clone();
        run_later(move || {
            let mut result = journal.change(&change);
            for _ in 1..TRIES {
                if result.is_ok() {
                    return;
                }
                std::thread::sleep(PAUSE);
                result = journal.change(&change);
            }
            if let Err(why) = result {
                tracing::warn!(
                    why,
                    "The list of files that are being received is not up to date"
                );
            }
        });
    }

    pub(super) fn note(self: &Arc<Self>, path: &Path, file: &File) -> Option<Note> {
        // Without this nobody could tell later who has written to the file.
        keep_write_time(file).ok()?;
        let entry = Entry::new(path, file)?;
        let receiving = Receiving::new(entry.volume, entry.id);
        let note = entry.clone();
        self.change_later(move |entries| entries.push(note.clone()));
        Some(Note {
            journal: self.clone(),
            entry,
            left: false,
            _receiving: receiving,
        })
    }

    /// The disk can be slow, so nobody waits for the checks.
    fn look(&self, told: &mut Told) -> Next {
        let entries = match self.read() {
            Ok(entries) => entries,
            Err(error) => {
                told.tell(None, Stays::io("list", &error));
                return Next::Again;
            }
        };
        let (mut done, mut next) = (Vec::new(), Next::Done);
        for entry in entries {
            if Receiving::has(entry.volume, entry.id) {
                continue;
            }
            match entry.remove() {
                Ok(()) => done.push(entry),
                Err(why) => {
                    told.tell(Some((entry.volume, entry.id)), why);
                    next = Next::Again;
                }
            }
        }
        // Otherwise the next look finds them gone.
        if let Err(why) = self.change(|entries| entries.retain(|entry| !done.contains(entry))) {
            tracing::warn!(
                why,
                "The list of files that are being received is not up to date"
            );
        }
        next
    }
}

/// Ends with the transfer. Only a stop of the whole app leaves the entry behind.
pub(super) struct Note {
    journal: Arc<Journal>,
    entry: Entry,
    /// The file could not be removed, so the next start has to do it.
    pub(super) left: bool,
    _receiving: Receiving,
}

impl Drop for Note {
    fn drop(&mut self) {
        if !self.left {
            let own = self.entry.clone();
            (self.journal).change_later(move |entries| entries.retain(|entry| *entry != own));
        }
    }
}

pub(super) fn journal() -> Option<Arc<Journal>> {
    JOURNAL.get().cloned()
}

/// Removes what the last run left behind. The files are looked up on another thread.
pub(in crate::files) fn start(dir: &Path) {
    static SWEEPER: Sweeper = Sweeper::new();
    let journal = JOURNAL.get_or_init(|| Journal::new(dir)).clone();
    let mut told = Told::default();
    SWEEPER.look(move || journal.look(&mut told));
}

#[cfg(test)]
mod tests {
    use super::super::{
        tests::{gone, Profile},
        Downloads, Partial,
    };
    use super::*;
    use windows::Win32::Storage::FileSystem::FILE_SHARE_DELETE;

    impl Journal {
        fn sweep(&self) -> Next {
            self.look(&mut Told::default())
        }
    }

    /// The list as it is after everything that was asked for.
    fn read(journal: &Journal) -> Vec<Entry> {
        let (done, wait) = std::sync::mpsc::channel();
        run_later(move || done.send(()).unwrap());
        wait.recv().unwrap();
        journal.read().unwrap()
    }

    fn read_only(path: &Path, on: bool) {
        let mut permissions = fs::metadata(path).unwrap().permissions();
        permissions.set_readonly(on);
        fs::set_permissions(path, permissions).unwrap();
    }

    fn begin(journal: &Arc<Journal>, home: &Profile) -> Partial {
        let dir = Downloads::under(home.0.clone()).unwrap();
        let (mut partial, _) =
            Partial::create_noted(dir, "report.txt", 9, Some(journal.clone())).unwrap();
        partial.append(0, b"half").unwrap();
        partial
    }

    /// What is left when the app stops in the middle: the file and its entry.
    fn crash(journal: &Arc<Journal>, home: &Profile) -> PathBuf {
        let mut partial = begin(journal, home);
        let path = partial.path.clone();
        partial.published = true;
        partial.note.as_mut().unwrap().left = true;
        drop(partial);
        assert!(path.exists() && !read(journal).is_empty());
        path
    }

    #[test]
    fn a_file_left_by_a_stop_is_removed_at_the_next_start() {
        let home = Profile::new();
        let journal = Journal::new(&home.0);
        let left = crash(&journal, &home);
        let running = begin(&journal, &home);
        let folder = left.parent().unwrap().to_owned();
        // Same kind of name, but nobody noted that this app made it.
        let other = folder.join(format!("{}.part", "a".repeat(32)));
        fs::write(&other, b"not ours").unwrap();
        fs::write(folder.join("report.txt"), b"not ours").unwrap();

        assert_eq!(read(&journal).len(), 2);
        // A new start knows only what is on the disk.
        assert_eq!(Journal::new(&home.0).sweep(), Next::Done);
        assert!(!left.exists());
        assert!(other.exists() && folder.join("report.txt").exists());
        // The transfer that is under way keeps its file and its entry.
        assert!(running.path.exists());
        assert_eq!(read(&journal).len(), 1);
        drop(running);
        assert!(read(&journal).is_empty());
    }

    #[test]
    fn a_transfer_does_not_wait_for_a_list_that_somebody_else_holds() {
        let home = Profile::new();
        let journal = Journal::new(&home.0);
        let busy = journal.write.lock().unwrap();
        let (done, finished) = std::sync::mpsc::channel();
        let saved = std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut partial = begin(&journal, &home);
                partial.append(4, b" done").unwrap();
                done.send(partial.publish("report.txt", || Ok(())).unwrap())
            });
            let saved = finished.recv_timeout(std::time::Duration::from_secs(10));
            drop(busy);
            saved
        });
        assert_eq!(saved.expect("waited for the list"), "report.txt");
        assert!(read(&journal).is_empty());
    }

    #[test]
    fn a_new_file_is_noted_although_the_list_was_held_for_a_moment() {
        let home = Profile::new();
        let journal = Journal::new(&home.0);
        let first = begin(&journal, &home);
        assert_eq!(read(&journal).len(), 1);
        let busy = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&journal.path)
            .unwrap();
        // One transfer ends and another one begins. Neither waits.
        drop(first);
        let second = begin(&journal, &home);
        std::thread::sleep(PAUSE);
        drop(busy);
        let noted: Vec<_> = (read(&journal).into_iter())
            .map(|entry| entry.path)
            .collect();
        assert_eq!(noted, std::slice::from_ref(&second.path));
        // The app stops here, and the next start finds the file.
        drop(second);
        assert!(read(&journal).is_empty());
    }

    /// Windows refuses the deletion at the end of a transfer. Meanwhile the user has written
    /// into the file, or has put another one in its place.
    #[test]
    fn a_failed_deletion_leaves_what_the_user_has_put_there() {
        let home = Profile::new();
        let journal = Journal::new(&home.0);
        for written_into in [true, false] {
            let mut partial = begin(&journal, &home);
            let path = partial.path.clone();
            partial.file.take();
            // Without the right to delete.
            let file = OpenOptions::new()
                .access_mode(FILE_READ_ATTRIBUTES.0 | FILE_WRITE_ATTRIBUTES.0)
                .open(&path);
            partial.file = Some(file.unwrap());
            let time = fs::metadata(&path).unwrap().modified().unwrap();
            if written_into {
                read_only(&path, false);
            } else {
                fs::rename(&path, path.with_extension("kept")).unwrap();
            }
            fs::write(&path, b"mine").unwrap();
            // Within one step of the clock the write time does not show it.
            let file = OpenOptions::new().write(true).open(&path).unwrap();
            file.set_modified(time).unwrap();
            drop(file);
            drop(partial);
            assert_eq!(fs::read(&path).unwrap(), b"mine", "into: {written_into}");
            // It is left to the next start, which sees that it is not ours any more.
            assert_eq!(read(&journal).len(), 1);
            journal.sweep();
            assert_eq!(fs::read(&path).unwrap(), b"mine", "into: {written_into}");
            assert!(read(&journal).is_empty());
        }
    }

    #[test]
    fn a_cancelled_or_failed_transfer_leaves_no_file() {
        let home = Profile::new();
        let journal = Journal::new(&home.0);
        for publish in [false, true] {
            let partial = begin(&journal, &home);
            let path = partial.path.clone();
            assert!(fs::metadata(&path).unwrap().permissions().readonly());
            if publish {
                assert!(partial.publish("x.txt", || Err("ended".into())).is_err());
            } else {
                drop(partial);
            }
            assert!(gone(&path), "partial still present, publish={publish}");
            assert!(
                read(&journal).is_empty(),
                "journal still contains transfer, publish={publish}"
            );
        }
    }

    #[test]
    fn a_finished_transfer_leaves_no_entry() {
        let home = Profile::new();
        let journal = Journal::new(&home.0);
        let mut partial = begin(&journal, &home);
        assert_eq!(read(&journal).len(), 1);
        partial.append(4, b" done").unwrap();
        let folder = partial.root().path.clone();
        let saved = partial.publish("report.txt", || Ok(())).unwrap();
        assert!(read(&journal).is_empty());
        journal.sweep();
        let saved = folder.join(saved);
        assert_eq!(fs::read(&saved).unwrap(), b"half done");
        assert!(!fs::metadata(&saved).unwrap().permissions().readonly());
    }

    #[test]
    fn a_file_that_took_the_name_is_never_removed() {
        let home = Profile::new();
        let journal = Journal::new(&home.0);
        // Another file with the same name.
        let left = crash(&journal, &home);
        let kept = left.with_extension("kept");
        fs::rename(&left, &kept).unwrap();
        fs::write(&left, b"someone else").unwrap();
        journal.sweep();
        assert_eq!(fs::read(&left).unwrap(), b"someone else");
        assert!(kept.exists());
        assert!(read(&journal).is_empty());

        // An entry that does not have the name of a partial file, whoever wrote it.
        let named = left.with_file_name("report.txt");
        fs::write(&named, b"mine").unwrap();
        let entry = Entry::new(&named, &File::open(&named).unwrap()).unwrap();
        let add = |entries: &mut Vec<_>| entries.push(entry.clone());
        journal.change(add).unwrap();
        journal.sweep();
        assert!(named.exists() && read(&journal).is_empty());

        // The file itself, but somebody has changed it since. Either the write time does not
        // show it, as after a mapped view, or the attribute was put back afterwards.
        for same_time in [true, false] {
            let left = crash(&journal, &home);
            let time = fs::metadata(&left).unwrap().modified().unwrap();
            assert!(fs::write(&left, b"mine").is_err());
            read_only(&left, false);
            fs::write(&left, b"mine").unwrap();
            if same_time {
                let file = OpenOptions::new().write(true).open(&left).unwrap();
                file.set_modified(time).unwrap();
            } else {
                read_only(&left, true);
            }
            journal.sweep();
            assert_eq!(fs::read(&left).unwrap(), b"mine", "same time: {same_time}");
            assert!(read(&journal).is_empty());
        }

        // A folder that was replaced with a link.
        let left = crash(&journal, &home);
        let folder = left.parent().unwrap().to_owned();
        let away = home.0.join("away");
        fs::rename(&folder, &away).unwrap();
        match std::os::windows::fs::symlink_dir(&away, &folder) {
            Ok(()) => {
                journal.sweep();
                assert!(away.join(left.file_name().unwrap()).exists());
            }
            // Windows may require developer mode or SeCreateSymbolicLinkPrivilege.
            Err(e) if e.raw_os_error() == Some(1314) || e.kind() == ErrorKind::PermissionDenied => {
            }
            Err(e) => panic!("Cannot create link fixture: {e}"),
        }
    }

    #[test]
    fn a_file_in_use_is_tried_again_and_the_list_stays_short() {
        let home = Profile::new();
        let journal = Journal::new(&home.0);
        let left = crash(&journal, &home);
        let busy = File::open(&left).unwrap();
        assert_eq!(journal.sweep(), Next::Again);
        assert!(left.exists());
        assert_eq!(read(&journal).len(), 1);
        drop(busy);
        assert_eq!(journal.sweep(), Next::Done);
        assert!(!left.exists() && read(&journal).is_empty());

        // Another program holds the list itself.
        let left = crash(&journal, &home);
        let busy = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&journal.path);
        assert_eq!(journal.sweep(), Next::Again);
        assert!(left.exists());
        drop(busy.unwrap());
        assert_eq!(journal.sweep(), Next::Done);
        assert!(!left.exists() && read(&journal).is_empty());

        let entry = |created| Entry {
            path: left.clone(),
            volume: 1,
            id: [1; 16],
            created,
            written: created,
        };
        let many = |entries: &mut Vec<_>| entries.extend((0..100).map(entry));
        journal.change(many).unwrap();
        let kept = read(&journal);
        assert_eq!(kept.len(), MAX_NOTES);
        assert_eq!(kept.last().unwrap().created, 99);
        // It could be replaced, but not read. What it says must not be lost.
        let busy = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_DELETE.0)
            .open(&journal.path);
        assert!(journal.change(|entries| entries.push(entry(7))).is_err());
        drop(busy.unwrap());
        assert!(read(&journal) == kept);
        // A damaged list is an empty one.
        fs::write(&journal.path, b"{").unwrap();
        journal.sweep();
        assert!(read(&journal).is_empty());
    }
}

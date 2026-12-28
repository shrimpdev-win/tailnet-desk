//! Files that the worker was still receiving when it or the PC stopped. Each one is noted
//! before its first byte, so that only files the worker made itself are ever removed.
use super::{
    file_id, final_path, folded, is_reparse_meta, lock_directory, mark_for_deletion,
    verify_partial_in_dir, FileActor, FileError,
};
use crate::{
    helper::console_user::quietly,
    partial_files::{keep_write_time, run_later, Next, Receiving, Stays, Sweeper, Told, UNTOUCHED},
    store::{partials::PartialNote, HostStore},
};
use std::{
    fs::{File, OpenOptions},
    io::ErrorKind,
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use windows::Win32::Storage::FileSystem::{
    DELETE, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_WRITE_ATTRIBUTES,
};

fn entry(path: &Path, file: &File, user: Option<String>) -> Option<PartialNote> {
    let id = file_id(file).ok()?;
    let meta = file.metadata().ok()?;
    Some(PartialNote {
        path: path.to_owned(),
        volume: id.VolumeSerialNumber,
        id: id.FileId.Identifier,
        created: meta.creation_time(),
        written: meta.last_write_time(),
        user,
    })
}

/// The name that `PartialFile::create` gives to a file.
fn staging_name(path: &Path) -> bool {
    let name = path.file_name().and_then(|name| name.to_str());
    name.and_then(|name| name.strip_suffix(".part"))
        .is_some_and(|id| {
            id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
}

/// The one reason that lasts until the next start.
const OTHER_FOLDER: &str = "other_folder";

fn stays(err: &FileError) -> Stays {
    let known = err.diag.as_deref().and_then(|diag| diag.rsplit_once(':'));
    let (stage, win32) = known.unwrap_or(("unknown", "0"));
    Stays::new(stage, win32.parse().unwrap_or(0))
}

/// Says why, unless there is nothing left to do for this file. Runs with the rights of its user.
/// `received` is where files are received now. Nothing is removed anywhere else.
fn remove(
    note: &PartialNote,
    received: &Path,
    lock: impl Fn(&Path) -> Result<File, FileError>,
) -> Result<(), Stays> {
    let Some(parent) = note.path.parent().filter(|_| staging_name(&note.path)) else {
        return Ok(());
    };
    // First, because an old folder can lie on a drive that does not answer any more.
    if folded(parent) != folded(received) {
        return Err(Stays::new(OTHER_FOLDER, 0));
    }
    // Holds the folder and everything above it, and refuses links on the way.
    let mut above: Vec<_> = parent.ancestors().collect();
    above.reverse();
    let mut locks = Vec::with_capacity(above.len());
    for dir in above {
        // The drive may be back later.
        locks.push(lock(dir).map_err(|err| stays(&err))?);
    }
    let real = locks.last().map(final_path).transpose();
    let real = real.map_err(|err| stays(&err))?;
    if real.is_none_or(|dir| folded(&dir) != folded(received)) {
        return Err(Stays::new("folder_moved", 0));
    }
    // A transfer that is still running shares its file with nobody. So whoever gets this
    // handle knows that no process of ours is writing the file, however new it is.
    let file = match OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0 | FILE_WRITE_ATTRIBUTES.0 | DELETE.0)
        .share_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(&note.path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(Stays::io("open_part", &error)),
    };
    let meta = file.metadata();
    let meta = meta.map_err(|error| Stays::io("part_meta", &error))?;
    let Some(now) = entry(&note.path, &file, note.user.clone()) else {
        return Err(Stays::new("part_id", 0));
    };
    let untouched = meta.file_attributes() & UNTOUCHED != 0;
    if !meta.is_file() || is_reparse_meta(&meta) || now != *note || !untouched {
        // Somebody else made it or may have written to it.
        return Ok(());
    }
    verify_partial_in_dir(&file, parent)
        .and_then(|()| mark_for_deletion(&file))
        .map_err(|err| stays(&err))
}

/// Nobody waits for it. A worker that starts before the sign-in goes on after it, so the look
/// itself waits for the user.
pub(super) fn sweep_later(store: &HostStore) {
    static SWEEPER: Sweeper = Sweeper::new();
    let (store, mut told) = (store.clone(), Told::default());
    let user =
        || match crate::host_worker::console_signed_in(crate::query_active_console_session_id()) {
            true => FileActor::query_active_console_user().map(Some),
            false => Ok(None),
        };
    SWEEPER.look(move || sweep(&store, user, &mut told));
}

/// The files of `own` with what became of them.
fn look(own: Vec<PartialNote>, base: &Path) -> Result<Vec<Looked>, FileError> {
    // Held until the end, so that nobody can put another folder in its place.
    let folder = lock_directory(&base.join("TailnetDesk"))?;
    let received: PathBuf = final_path(&folder)?;
    let look = |note: PartialNote| {
        let result = remove(&note, &received, lock_directory);
        (note, result)
    };
    Ok(own.into_iter().map(look).collect())
}

type Looked = (PartialNote, Result<(), Stays>);

/// Removes what the last run left behind for this user. The files of others wait for them.
/// `actor` is `None` while nobody is signed in.
fn sweep(
    store: &HostStore,
    actor: impl FnOnce() -> Result<Option<FileActor>, FileError>,
    told: &mut Told,
) -> Next {
    let mut notes = match store.partial_files() {
        Ok(notes) => notes,
        Err(err) => {
            told.tell(None, Stays::new(format!("list: {err}"), 0));
            return Next::Again;
        }
    };
    notes.retain(|note| !Receiving::has(note.volume, note.id));
    if notes.is_empty() {
        return Next::Done;
    }
    let look = || actor()?.map(|actor| look_as(&actor, notes)).transpose();
    let looked = match quietly(look) {
        Ok(Some(looked)) => looked,
        Ok(None) => {
            told.tell(None, Stays::new("no_user", 0));
            return Next::Waiting;
        }
        Err(err) => {
            told.tell(None, stays(&err));
            return Next::Again;
        }
    };
    let (mut done, mut next) = (Vec::new(), Next::Done);
    for (note, result) in looked {
        match result {
            Ok(()) => done.push(note),
            Err(why) => {
                if why.stage != OTHER_FOLDER {
                    next = Next::Again;
                }
                told.tell(Some((note.volume, note.id)), why);
            }
        }
    }
    if let Err(err) = store.change_partial_files(|notes| notes.retain(|n| !done.contains(n))) {
        tracing::warn!(%err, "cannot update the list of received files");
        next = Next::Again;
    }
    next
}

fn look_as(actor: &FileActor, notes: Vec<PartialNote>) -> Result<Vec<Looked>, FileError> {
    let user = actor.user_sid()?;
    let own: Vec<_> = notes.into_iter().filter(|n| n.user == user).collect();
    if own.is_empty() {
        return Ok(Vec::new());
    }
    // Outside of the rights of the user, like for a new file.
    let base = actor.resolve_downloads_base()?;
    actor.with_context(|| Ok(look(own, &base)))?
}

/// Ends with the transfer. Only a stop of the whole worker leaves the entry behind.
pub(super) struct Note {
    store: HostStore,
    entry: PartialNote,
    /// The file could not be removed, so the next start has to do it.
    pub(super) left: bool,
    _receiving: Receiving,
}

impl Note {
    /// The list gets it a moment later and as SYSTEM, because it is not for the user.
    pub(super) fn new(
        store: &HostStore,
        path: &Path,
        file: &File,
        actor: &FileActor,
    ) -> Option<Self> {
        // Without this nobody could tell later who has written to the file.
        keep_write_time(file).ok()?;
        let entry = entry(path, file, actor.user_sid().ok()?)?;
        let receiving = Receiving::new(entry.volume, entry.id);
        let (list, note) = (store.clone(), entry.clone());
        run_later(move || {
            if let Err(err) = list.change_partial_files(|notes| notes.push(note)) {
                tracing::warn!(%err, "cannot note a file that is being received");
            }
        });
        Some(Self {
            store: store.clone(),
            entry,
            left: false,
            _receiving: receiving,
        })
    }
}

impl Drop for Note {
    fn drop(&mut self) {
        if self.left {
            return;
        }
        let (list, entry) = (self.store.clone(), self.entry.clone());
        run_later(move || {
            if let Err(err) = list.change_partial_files(|notes| notes.retain(|n| *n != entry)) {
                tracing::warn!(%err, "cannot update the list of received files");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        tests::{gone, temp_actor},
        PartialFile,
    };
    use super::*;
    use crate::{helper::console_user::Check, log_file::logged, partial_files::settle};
    use std::{fs, path::PathBuf, sync::mpsc, time::Duration};
    use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_ARCHIVE;

    /// The list as it is after everything that was asked for.
    fn store(dir: &Path) -> HostStore {
        settle();
        HostStore::for_dir(dir.join("store"), false)
    }

    fn sweep(store: &HostStore, actor: &FileActor) -> Next {
        super::sweep(store, || Ok(Some(actor.clone())), &mut Told::default())
    }

    // Reading the list during a rewrite can itself hit a Windows sharing violation.
    fn watch_sweep(
        sweeper: &Sweeper,
        mut run: impl FnMut() -> Next + Send + 'static,
    ) -> mpsc::Receiver<()> {
        let (done, wait) = mpsc::channel();
        sweeper.look(move || {
            let next = run();
            if next == Next::Done {
                done.send(()).unwrap();
            }
            next
        });
        wait
    }

    fn begin(dir: &Path, actor: &FileActor) -> PartialFile {
        let (partial, _) = PartialFile::create(actor.clone(), "report.txt", 9).unwrap();
        let mut partial = partial.noted(&store(dir));
        partial.append(0, b"half").unwrap();
        partial
    }

    /// Ends like a process that was stopped: the handle is closed and nothing cleans up.
    fn crash(dir: &Path, actor: &FileActor) -> PathBuf {
        let mut partial = begin(dir, actor);
        let path = partial.part_path.clone();
        partial.published = true;
        partial.note.as_mut().unwrap().left = true;
        drop(partial);
        assert!(path.exists());
        path
    }

    fn read_only(path: &Path, on: bool) {
        let mut permissions = fs::metadata(path).unwrap().permissions();
        permissions.set_readonly(on);
        fs::set_permissions(path, permissions).unwrap();
    }

    fn write_mapped(path: &Path, bytes: &[u8]) {
        use std::{ffi::c_void, os::windows::io::AsRawHandle, ptr::null};
        #[link(name = "kernel32")]
        extern "system" {
            fn CreateFileMappingW(
                file: *mut c_void,
                security: *const c_void,
                protect: u32,
                size_high: u32,
                size_low: u32,
                name: *const u16,
            ) -> *mut c_void;
            fn MapViewOfFile(
                mapping: *mut c_void,
                access: u32,
                offset_high: u32,
                offset_low: u32,
                bytes: usize,
            ) -> *mut u8;
            fn UnmapViewOfFile(view: *const u8) -> i32;
            fn CloseHandle(handle: *mut c_void) -> i32;
        }
        let (page_readwrite, file_map_write) = (4, 2);
        let mut options = OpenOptions::new();
        let file = options.read(true).write(true).open(path).unwrap();
        assert!(file.metadata().unwrap().len() >= bytes.len() as u64);
        // SAFETY: The view is as large as the file, which holds all the bytes, and it is only
        // used before it is closed.
        unsafe {
            let raw = file.as_raw_handle();
            let mapping = CreateFileMappingW(raw, null(), page_readwrite, 0, 0, null());
            let view = MapViewOfFile(mapping, file_map_write, 0, 0, 0);
            assert!(!mapping.is_null() && !view.is_null());
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), view, bytes.len());
            assert!(UnmapViewOfFile(view) != 0 && CloseHandle(mapping) != 0);
        }
    }

    /// Windows refuses the deletion at the end of a transfer. Meanwhile the user has written
    /// into the file, or has put another one in its place.
    #[test]
    fn a_failed_deletion_leaves_what_the_user_has_put_there() {
        let (dir, actor) = temp_actor("left-refused");
        for written_into in [true, false] {
            let mut partial = begin(&dir, &actor);
            let path = partial.part_path.clone();
            partial.file.take();
            // Without the right to delete.
            let file = OpenOptions::new()
                .access_mode(FILE_READ_ATTRIBUTES.0 | FILE_WRITE_ATTRIBUTES.0)
                .open(&path);
            partial.file = Some(file.unwrap());
            if written_into {
                read_only(&path, false);
            } else {
                fs::rename(&path, path.with_extension("kept")).unwrap();
            }
            fs::write(&path, b"mine").unwrap();
            drop(partial);
            assert_eq!(fs::read(&path).unwrap(), b"mine", "into: {written_into}");
            // It is left to the next start, which sees that it is not ours any more.
            assert_eq!(store(&dir).partial_files().unwrap().len(), 1);
            sweep(&store(&dir), &actor);
            assert_eq!(fs::read(&path).unwrap(), b"mine", "into: {written_into}");
            assert!(store(&dir).partial_files().unwrap().is_empty());
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_cancelled_or_failed_transfer_leaves_no_file() {
        let (dir, actor) = temp_actor("left-cancelled");
        for publish in [false, true] {
            let partial = begin(&dir, &actor);
            let path = partial.part_path.clone();
            assert!(fs::metadata(&path).unwrap().permissions().readonly());
            if publish {
                assert!(partial.publish("x.txt", || Err("ended".into())).is_err());
            } else {
                drop(partial);
            }
            assert!(gone(&path), "partial still present, publish={publish}");
            assert!(
                store(&dir).partial_files().unwrap().is_empty(),
                "journal still contains transfer, publish={publish}"
            );
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_new_start_removes_only_what_the_worker_was_receiving() {
        let (dir, actor) = temp_actor("left");
        let left = crash(&dir, &actor);
        let running = begin(&dir, &actor);
        let folder = left.parent().unwrap();
        // The same kind of name, but nobody noted that the worker made it.
        let other = folder.join(format!("{}.part", "a".repeat(32)));
        fs::write(&other, b"not ours").unwrap();
        let list = store(&dir);
        // What is still being received is no file that stays.
        let lines = logged(|| assert_eq!(sweep(&list, &actor), Next::Done));
        assert!(lines.is_empty(), "{lines:?}");
        assert!(!left.exists() && other.exists());
        // The transfer that is under way keeps its file and its entry.
        assert!(running.part_path.exists());
        assert_eq!(store(&dir).partial_files().unwrap().len(), 1);
        drop(running);
        assert!(store(&dir).partial_files().unwrap().is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_transfer_does_not_wait_for_a_list_that_somebody_else_holds() {
        let (dir, actor) = temp_actor("left-held");
        crash(&dir, &actor);
        let list = store(&dir);
        let busy = list.lock_partial_files();
        let (done, finished) = std::sync::mpsc::channel();
        let sweeper = Sweeper::new();
        let swept = watch_sweep(&sweeper, {
            let (list, actor) = (list.clone(), actor.clone());
            move || sweep(&list, &actor)
        });
        let transfer = std::thread::spawn({
            let (list, actor) = (list.clone(), actor.clone());
            move || {
                let (partial, _) = PartialFile::create(actor, "new.txt", 3).unwrap();
                let mut partial = partial.noted(&list);
                partial.append(0, b"new").unwrap();
                done.send(partial.publish("new.txt", || Ok(())).unwrap())
            }
        });
        let saved = finished.recv_timeout(std::time::Duration::from_secs(10));
        drop(busy);
        transfer.join().unwrap().unwrap();
        assert_eq!(saved.expect("waited for the list"), "new.txt");
        swept.recv_timeout(Duration::from_secs(20)).unwrap();
        assert!(store(&dir).partial_files().unwrap().is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    /// As after a power loss: the worker starts before the sign-in, and then a scan holds the
    /// file for a while. Nothing starts anew.
    #[test]
    fn a_file_that_somebody_holds_is_removed_once_it_is_free() {
        const SHORT: [Duration; 1000] = [Duration::from_millis(20); 1000];
        let (dir, actor) = temp_actor("left-scanned");
        for changed in [false, true] {
            let left = crash(&dir, &actor);
            if changed {
                read_only(&left, false);
                fs::write(&left, b"mine").unwrap();
            }
            let mut scan = Some(File::open(&left).unwrap());
            let list = store(&dir);
            let sweeper = Sweeper::with_pauses(&SHORT);
            let (held, observed) = mpsc::channel();
            let swept = watch_sweep(&sweeper, {
                let (list, actor, path) = (list.clone(), actor.clone(), left.clone());
                let mut told = Told::default();
                let mut looks = 0;
                move || {
                    looks += 1;
                    let user = (looks > 3).then(|| actor.clone());
                    let next = super::sweep(&list, || Ok(user), &mut told);
                    if looks == 7 {
                        held.send((next, path.exists(), list.partial_files().unwrap().len()))
                            .unwrap();
                        drop(scan.take());
                    }
                    next
                }
            });
            let timeout = Duration::from_secs(20);
            assert_eq!(
                observed.recv_timeout(timeout).unwrap(),
                (Next::Again, true, 1)
            );
            swept.recv_timeout(timeout).unwrap();
            assert!(list.partial_files().unwrap().is_empty());
            assert_eq!(left.exists(), changed);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn each_reason_why_a_file_stays_is_logged_once() {
        let (dir, actor) = temp_actor("left-told");
        let left = crash(&dir, &actor);
        let list = store(&dir);
        let mut told = Told::default();
        // What each of several looks does, and the one line that all of them write.
        let mut check = |actor: Result<Option<&FileActor>, ()>, next, stage: &str, win32| {
            let lines = logged(|| {
                for _ in 0..3 {
                    // Everywhere else both of these write a line of their own.
                    let user = || match actor {
                        Ok(actor) => Ok(actor.cloned()),
                        Err(()) => {
                            Check::new("console", 0).warn("query_console", None);
                            Err(FileError::recorded("unavailable", "known_downloads", 3))
                        }
                    };
                    assert_eq!(super::sweep(&list, user, &mut told), next, "{stage}");
                }
            });
            assert_eq!(lines.len(), 1, "{lines:?}");
            let why = format!("stage={stage} win32={win32}\n");
            assert!(lines[0].contains(&why), "{lines:?}");
            let name = left.file_stem().unwrap().to_str().unwrap();
            assert!(!lines[0].contains(name) && !lines[0].contains("Tailnet\\"));
        };
        check(Err(()), Next::Again, "known_downloads", 3);
        check(Ok(None), Next::Waiting, "no_user", 0);
        let scan = File::open(&left).unwrap();
        check(Ok(Some(&actor)), Next::Again, "open_part", 32);
        drop(scan);
        let (elsewhere, moved) = temp_actor("left-told-moved");
        check(Ok(Some(&moved)), Next::Again, "open_dir", 2);
        fs::create_dir(elsewhere.join("TailnetDesk")).unwrap();
        check(Ok(Some(&moved)), Next::Done, OTHER_FOLDER, 0);
        assert_eq!(sweep(&list, &actor), Next::Done);
        assert!(!left.exists());
        for dir in [dir, elsewhere] {
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn nothing_is_opened_for_a_note_of_another_folder() {
        let (dir, actor) = temp_actor("left-old-drive");
        let left = crash(&dir, &actor);
        let note = store(&dir).partial_files().unwrap().remove(0);
        // Files are received on another drive now, and the old one does not answer.
        let hangs = |_: &Path| panic!("waits for the old drive");
        let elsewhere = Path::new(r"D:\Downloads\TailnetDesk");
        assert!(remove(&note, elsewhere, hangs).is_err());
        // The same note is good where it belongs.
        let received = note.path.parent().unwrap().to_owned();
        assert!(remove(&note, &received, lock_directory).is_ok() && !left.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_finished_transfer_leaves_no_entry() {
        let (dir, actor) = temp_actor("left-none");
        let mut partial = begin(&dir, &actor);
        assert_eq!(store(&dir).partial_files().unwrap().len(), 1);
        partial.append(4, b" done").unwrap();
        let folder = partial.downloads.final_dir_path.clone();
        let began = partial.file.as_ref().unwrap().metadata().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));
        let saved = partial.publish("report.txt", || Ok(())).unwrap();
        // The time of the file is the one at which it was complete.
        let done = fs::metadata(folder.join(&saved)).unwrap();
        assert!(!done.permissions().readonly());
        // Backup programs look at it.
        assert_ne!(done.file_attributes() & FILE_ATTRIBUTE_ARCHIVE.0, 0);
        assert!(done.last_write_time() > began.last_write_time());
        assert!(done.modified().unwrap().elapsed().unwrap().as_secs() < 60);
        assert!(store(&dir).partial_files().unwrap().is_empty());
        sweep(&store(&dir), &actor);
        assert_eq!(fs::read(folder.join(saved)).unwrap(), b"half done");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_file_that_took_the_name_is_never_removed() {
        let (dir, actor) = temp_actor("left-other");
        let left = crash(&dir, &actor);
        let kept = left.with_extension("kept");
        fs::rename(&left, &kept).unwrap();
        fs::write(&left, b"someone else").unwrap();
        sweep(&store(&dir), &actor);
        assert_eq!(fs::read(&left).unwrap(), b"someone else");
        assert!(kept.exists());
        assert!(store(&dir).partial_files().unwrap().is_empty());

        // An entry without the name of a partial file, whoever wrote it.
        let named = left.with_file_name("report.txt");
        fs::write(&named, b"mine").unwrap();
        let note = entry(&named, &File::open(&named).unwrap(), None).unwrap();
        store(&dir)
            .change_partial_files(|notes| notes.push(note))
            .unwrap();
        sweep(&store(&dir), &actor);
        assert!(named.exists() && store(&dir).partial_files().unwrap().is_empty());

        // The file itself, but somebody has changed it since: with a mapped view, which the
        // write time does not show, or with the attribute put back afterwards.
        for mapped in [true, false] {
            let left = crash(&dir, &actor);
            let time = fs::metadata(&left).unwrap().last_write_time();
            assert!(fs::write(&left, b"mine").is_err());
            read_only(&left, false);
            if mapped {
                write_mapped(&left, b"mine");
                assert_eq!(fs::metadata(&left).unwrap().last_write_time(), time);
            } else {
                // The clock of Windows can stand still for 16 ms, and nobody is that fast.
                fs::write(&left, b"mine").unwrap();
                while fs::metadata(&left).unwrap().last_write_time() == time {
                    fs::write(&left, b"mine").unwrap();
                }
                read_only(&left, true);
            }
            sweep(&store(&dir), &actor);
            assert_eq!(fs::read(&left).unwrap(), b"mine", "mapped: {mapped}");
            assert!(store(&dir).partial_files().unwrap().is_empty());
        }

        // A folder that was replaced with a link.
        let left = crash(&dir, &actor);
        let folder = left.parent().unwrap().to_owned();
        let away = dir.join("away");
        fs::rename(&folder, &away).unwrap();
        let linked = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .args([&folder, &away])
            .output()
            .is_ok_and(|out| out.status.success());
        assert!(linked, "cannot create the link");
        sweep(&store(&dir), &actor);
        assert!(away.join(left.file_name().unwrap()).exists());
        fs::remove_dir(&folder).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_file_in_use_or_of_another_user_waits_and_the_list_stays_short() {
        let (dir, actor) = temp_actor("left-busy");
        let left = crash(&dir, &actor);
        let busy = File::open(&left).unwrap();
        sweep(&store(&dir), &actor);
        assert!(left.exists());
        assert_eq!(store(&dir).partial_files().unwrap().len(), 1);
        drop(busy);
        let own_by = |user: Option<&str>| {
            store(&dir)
                .change_partial_files(|notes| notes[0].user = user.map(str::to_owned))
                .unwrap();
        };
        own_by(Some("S-1-5-21-1"));
        sweep(&store(&dir), &actor);
        assert!(left.exists());
        assert_eq!(store(&dir).partial_files().unwrap().len(), 1);
        own_by(None);
        sweep(&store(&dir), &actor);
        assert!(!left.exists());
        assert!(store(&dir).partial_files().unwrap().is_empty());

        // The folder for received files is another one now.
        let left = crash(&dir, &actor);
        let (elsewhere, moved) = temp_actor("left-moved");
        fs::create_dir(elsewhere.join("TailnetDesk")).unwrap();
        sweep(&store(&dir), &moved);
        assert!(left.exists());
        assert_eq!(store(&dir).partial_files().unwrap().len(), 1);
        sweep(&store(&dir), &actor);
        assert!(!left.exists());
        fs::remove_dir_all(elsewhere).unwrap();

        let note = |created| PartialNote {
            path: left.clone(),
            volume: 1,
            id: [1; 16],
            created,
            written: created,
            user: None,
        };
        store(&dir)
            .change_partial_files(|notes| notes.extend((0..100).map(note)))
            .unwrap();
        let kept = store(&dir).partial_files().unwrap();
        assert_eq!(kept.len(), 64);
        assert_eq!(kept.last().unwrap().created, 99);
        fs::remove_dir_all(dir).unwrap();
    }
}

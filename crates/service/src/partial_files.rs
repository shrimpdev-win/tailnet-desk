//! What the service and the app share to remove partial files after a crash or power loss.
use crate::log_file::STATE_CHANGE;
use std::{
    fs::File,
    io,
    os::windows::{fs::MetadataExt, io::AsRawHandle},
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{
        mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender},
        Mutex,
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use windows::Win32::{
    Foundation::{BOOLEAN, HANDLE},
    Storage::FileSystem::{
        FileBasicInfo, FileDispositionInfo, SetFileInformationByHandle, FILE_ATTRIBUTE_ARCHIVE,
        FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY, FILE_BASIC_INFO, FILE_DISPOSITION_INFO,
    },
};

type Job = Box<dyn FnOnce() + Send>;

/// The way to a thread that is started for the first one who needs it. If that fails, the next
/// one tries again.
fn sender<T>(
    slot: &Mutex<Option<SyncSender<T>>>,
    start: impl FnOnce() -> io::Result<SyncSender<T>>,
) -> Option<SyncSender<T>> {
    let mut slot = slot.lock().unwrap_or_else(|e| e.into_inner());
    if slot.is_none() {
        match start() {
            Ok(sender) => *slot = Some(sender),
            Err(error) => tracing::warn!(%error, "cannot start a thread for partial files"),
        }
    }
    slot.clone()
}

/// Runs the job on one thread of its own, after all earlier ones. No transfer waits for the
/// list of partial files or for a look at old ones, not even if a disk stops answering. If
/// too much waits already, the job is left out, and at worst a partial file stays.
pub fn run_later(job: impl FnOnce() + Send + 'static) {
    static QUEUE: Mutex<Option<SyncSender<Job>>> = Mutex::new(None);
    let queue = sender(&QUEUE, || {
        let (sender, jobs) = sync_channel::<Job>(256);
        let run = move || {
            for job in jobs {
                let _ = catch_unwind(AssertUnwindSafe(job));
            }
        };
        let thread = thread::Builder::new().name("partial-files".into());
        thread.spawn(run).map(|_| sender)
    });
    let sent = queue.is_some_and(|queue| queue.try_send(Box::new(job)).is_ok());
    if !sent {
        tracing::warn!("the list of partial files is not up to date");
    }
}

/// Between the tries for a file that stays. A scan after a power loss can hold a big file for
/// minutes.
const PAUSES: [Duration; 5] = [
    Duration::from_secs(15),
    Duration::from_secs(30),
    Duration::from_secs(60),
    Duration::from_secs(120),
    Duration::from_secs(240),
];

/// What a look at the files of an earlier run leaves to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    /// Nothing, or nothing that could change before the next start.
    Done,
    /// The reason can pass, so it is tried again a few times.
    Again,
    /// Nobody has signed in yet. That can take hours, so it does not count as a try.
    Waiting,
}

/// Looks for the files of an earlier run on one thread of its own, so there are never two looks
/// at once, and neither a pause nor a disk that does not answer holds up the list.
pub struct Sweeper {
    ask: Mutex<Option<SyncSender<()>>>,
    pauses: &'static [Duration],
}

impl Default for Sweeper {
    fn default() -> Self {
        Self::new()
    }
}

impl Sweeper {
    pub const fn new() -> Self {
        Self::with_pauses(&PAUSES)
    }

    pub(crate) const fn with_pauses(pauses: &'static [Duration]) -> Self {
        Self {
            ask: Mutex::new(None),
            pauses,
        }
    }

    /// Looks now, or right after a look that is under way. The first caller sets how.
    pub fn look(&self, sweep: impl FnMut() -> Next + Send + 'static) {
        let ask = sender(&self.ask, || {
            let (ask, asked) = sync_channel(1);
            let pauses = self.pauses;
            let thread = thread::Builder::new().name("partial-sweep".into());
            let run = move || keep_looking(&asked, pauses, sweep);
            thread.spawn(run).map(|_| ask)
        });
        if let Some(ask) = ask {
            // If one is waiting already, that one is enough.
            let _ = ask.try_send(());
        }
    }
}

fn keep_looking(asked: &Receiver<()>, pauses: &[Duration], mut sweep: impl FnMut() -> Next) {
    while asked.recv().is_ok() {
        let mut left = pauses.iter();
        loop {
            let pause = match catch_unwind(AssertUnwindSafe(&mut sweep)).unwrap_or(Next::Done) {
                Next::Done => None,
                Next::Again => left.next(),
                Next::Waiting => pauses.first(),
            };
            let Some(pause) = pause else { break };
            match asked.recv_timeout(*pause) {
                Ok(()) => left = pauses.iter(),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}

/// The volume and the number of a file.
type FileId = (u64, [u8; 16]);

/// Why a file of an earlier run stays. Never with its path or name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stays {
    pub stage: String,
    pub win32: u32,
}

impl Stays {
    pub fn new(stage: impl Into<String>, win32: u32) -> Self {
        let stage = stage.into();
        Self { stage, win32 }
    }

    pub fn io(stage: &str, error: &io::Error) -> Self {
        let code = error.raw_os_error().and_then(|code| code.try_into().ok());
        Self::new(stage, code.unwrap_or(0))
    }
}

/// The reasons that are in the log already, so that not every try writes them again.
#[derive(Default)]
pub struct Told(Vec<(Option<FileId>, Stays)>);

impl Told {
    /// `file` is `None` if no file was looked at.
    pub fn tell(&mut self, file: Option<FileId>, why: Stays) {
        let new = (file, why);
        if self.0.contains(&new) {
            return;
        }
        let Stays { stage, win32 } = &new.1;
        if file.is_some() {
            tracing::warn!(target: STATE_CHANGE, stage, win32, "a partial file of an earlier run stays");
        } else {
            tracing::warn!(target: STATE_CHANGE, stage, win32, "cannot look for partial files of an earlier run");
        }
        self.0.push(new);
    }
}

static RECEIVING: Mutex<Vec<FileId>> = Mutex::new(Vec::new());

/// A file that this process is receiving. It is in the list as well, but not left behind.
pub struct Receiving(FileId);

impl Receiving {
    pub fn new(volume: u64, id: [u8; 16]) -> Self {
        let file = (volume, id);
        RECEIVING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(file);
        Self(file)
    }

    pub fn has(volume: u64, id: [u8; 16]) -> bool {
        let files = RECEIVING.lock().unwrap_or_else(|e| e.into_inner());
        files.contains(&(volume, id))
    }
}

impl Drop for Receiving {
    fn drop(&mut self) {
        let mut files = RECEIVING.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(at) = files.iter().position(|file| *file == self.0) {
            files.swap_remove(at);
        }
    }
}

/// A partial file is created with this attribute. The handle that creates it can write all
/// the same, but nobody else can, not even with a mapped view, without taking it away first.
pub const UNTOUCHED: u32 = FILE_ATTRIBUTE_READONLY.0;

fn set_basic(file: &File, info: FILE_BASIC_INFO) -> io::Result<()> {
    // SAFETY: The handle is live and the synchronous call only borrows info.
    unsafe {
        SetFileInformationByHandle(
            HANDLE(file.as_raw_handle()),
            FileBasicInfo,
            std::ptr::from_ref(&info).cast(),
            size_of::<FILE_BASIC_INFO>() as u32,
        )
    }
    .map_err(io::Error::from)
}

/// `info` with the attributes of the file, with or without `UNTOUCHED`.
fn marked(file: &File, untouched: bool, info: FILE_BASIC_INFO) -> FILE_BASIC_INFO {
    // What a new file has, if they cannot be read.
    let other = file
        .metadata()
        .map_or(FILE_ATTRIBUTE_ARCHIVE.0, |meta| meta.file_attributes())
        & !UNTOUCHED;
    let attributes = match (untouched, other) {
        (true, _) => other | UNTOUCHED,
        // Zero would leave them as they are.
        (false, 0) => FILE_ATTRIBUTE_NORMAL.0,
        (false, _) => other,
    };
    FILE_BASIC_INFO {
        FileAttributes: attributes,
        ..info
    }
}

/// From now on, writing with this handle does not change the write time of the file. A
/// program that takes the attribute away for a moment to write shows in the time.
pub fn keep_write_time(file: &File) -> io::Result<()> {
    // Zero leaves everything else as it is.
    set_basic(
        file,
        FILE_BASIC_INFO {
            LastWriteTime: -1,
            ..Default::default()
        },
    )
}

/// Makes a normal file of a complete one, with the time of now. From here on it looks like
/// one that somebody has changed, so if it cannot be published or deleted, it stays.
pub fn complete(file: &File) -> io::Result<()> {
    // Windows counts steps of 100 ns since 1601.
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|now| i64::try_from(now.as_nanos() / 100).ok())
        .map_or(0, |now| now + 116_444_736_000_000_000);
    let time = FILE_BASIC_INFO {
        LastWriteTime: now,
        ..Default::default()
    };
    if set_basic(file, marked(file, false, time)).is_err() {
        // The time is not worth a complete file, but nobody gets a read-only one.
        set_basic(file, marked(file, false, FILE_BASIC_INFO::default()))?;
        tracing::warn!("a received file keeps the time at which its transfer began");
    }
    Ok(())
}

/// Deletes exactly the partial file that this handle has open. It must grant DELETE and
/// FILE_WRITE_ATTRIBUTES, and share the file with nobody.
pub fn delete(file: &File) -> io::Result<()> {
    let untouched = file
        .metadata()
        .is_ok_and(|meta| meta.file_attributes() & UNTOUCHED != 0);
    // Windows does not delete a file that has the attribute.
    set_basic(file, marked(file, false, FILE_BASIC_INFO::default()))?;
    let info = FILE_DISPOSITION_INFO {
        DeleteFile: BOOLEAN(1),
    };
    // SAFETY: The handle is live and the synchronous call only borrows info.
    unsafe {
        SetFileInformationByHandle(
            HANDLE(file.as_raw_handle()),
            FileDispositionInfo,
            std::ptr::from_ref(&info).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    }
    .map_err(|error| {
        // For the next try. If this fails as well, the file stays for good. So does one that
        // had lost the attribute: somebody may have written to it.
        if untouched {
            let _ = set_basic(file, marked(file, true, FILE_BASIC_INFO::default()));
        }
        error.into()
    })
}

/// Waits for all jobs up to now.
#[cfg(test)]
pub(crate) fn settle() {
    let (done, wait) = sync_channel(1);
    run_later(move || done.send(()).unwrap());
    wait.recv().unwrap();
}

/// Waits until it is so, for a sweep on its own thread.
#[cfg(test)]
pub(crate) fn eventually(what: &str, mut so: impl FnMut() -> bool) {
    let end = std::time::Instant::now() + Duration::from_secs(20);
    while !so() {
        assert!(std::time::Instant::now() < end, "never: {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(test)]
#[test]
fn a_thread_that_could_not_be_started_is_tried_again() {
    let slot = Mutex::new(None);
    assert!(sender(&slot, || Err(io::ErrorKind::OutOfMemory.into())).is_none());
    let (first, jobs) = sync_channel(1);
    let started = sender(&slot, || Ok(first)).unwrap();
    started.send(1).unwrap();
    // It is started only once.
    let again = sender(&slot, || panic!("a second thread")).unwrap();
    assert_eq!(jobs.recv(), Ok(1));
    again.send(2).unwrap();
    assert_eq!(jobs.recv(), Ok(2));
}

#[cfg(test)]
#[test]
fn a_look_is_repeated_a_few_times_and_never_twice_at_once() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering::SeqCst},
        Arc,
    };
    const SHORT: [Duration; 3] = [Duration::from_millis(1); 3];
    let (looks, busy) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let sweeper = Sweeper::with_pauses(&SHORT);
    let ask = || {
        let (looks, busy) = (looks.clone(), busy.clone());
        sweeper.look(move || {
            assert_eq!(busy.fetch_add(1, SeqCst), 0, "two at once");
            thread::sleep(Duration::from_millis(1));
            busy.fetch_sub(1, SeqCst);
            // Nobody is there for more looks than there are pauses.
            match looks.fetch_add(1, SeqCst) {
                0..10 => Next::Waiting,
                _ => Next::Again,
            }
        });
    };
    let settled = |count| {
        eventually("enough looks", || looks.load(SeqCst) >= count);
        thread::sleep(Duration::from_millis(100));
        assert_eq!(looks.load(SeqCst), count);
    };
    ask();
    // The first one after somebody came, and one after each pause.
    settled(10 + 4);
    ask();
    settled(10 + 4 + 4);

    // Somebody asks in the last pause, which would take an hour.
    const LONG: [Duration; 3] = [
        Duration::from_millis(1),
        Duration::from_millis(1),
        Duration::from_secs(3600),
    ];
    let looks = Arc::new(AtomicUsize::new(0));
    let sweeper = Sweeper::with_pauses(&LONG);
    for round in 1..=2 {
        let looks = looks.clone();
        let count = looks.clone();
        sweeper.look(move || {
            looks.fetch_add(1, SeqCst);
            Next::Again
        });
        eventually("a whole round", || count.load(SeqCst) == 3 * round);
    }
}

#[cfg(test)]
#[test]
fn a_complete_file_keeps_its_other_attributes() {
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN;
    let name = format!("td-partial-{:032x}", rand::random::<u128>());
    let path = std::env::temp_dir().join(name);
    let known = UNTOUCHED | FILE_ATTRIBUTE_ARCHIVE.0 | FILE_ATTRIBUTE_HIDDEN.0;
    for other in [FILE_ATTRIBUTE_ARCHIVE.0, FILE_ATTRIBUTE_HIDDEN.0, 0] {
        let file = File::options()
            .write(true)
            .create_new(true)
            .attributes(UNTOUCHED)
            .open(&path)
            .unwrap();
        let attributes = || file.metadata().unwrap().file_attributes() & known;
        let info = FILE_BASIC_INFO {
            FileAttributes: UNTOUCHED | other,
            ..Default::default()
        };
        set_basic(&file, info).unwrap();
        assert_eq!(attributes(), UNTOUCHED | other);
        complete(&file).unwrap();
        assert_eq!(attributes(), other);
        drop(file);
        std::fs::remove_file(&path).unwrap();
    }
}

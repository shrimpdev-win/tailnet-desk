//! Keeps the warnings of the service and its worker in `%ProgramData%\TailnetDesk\service.log`,
//! and those of the app in `app.log` next to its settings.
use crate::{is_running_as_system, now_unix, store};
use std::{
    cell::LazyCell,
    collections::HashMap,
    fmt::{Debug, Write},
    io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, Receiver, SyncSender},
        Arc, Mutex, OnceLock,
    },
    thread,
    time::{Duration, Instant},
};
use tracing::{
    callsite::Identifier,
    field::{Field, Visit},
    level_filters::LevelFilter,
    span::{Attributes, Id, Record},
    Event, Metadata, Subscriber,
};

/// The same line of code writes once in this time. Its repeats are only counted.
const QUIET: Duration = Duration::from_secs(60);
/// The target of lines that are only logged when a state changes. Each of them is written, or
/// the log would name an older state than the last one.
pub(crate) const STATE_CHANGE: &str = "tailnet_desk_service::state";
const MAX_TEXT_BYTES: usize = 300;
const MAX_LINE_BYTES: usize = 1500;
const MAX_WAITING_LINES: usize = 256;
/// How long the end of the process may wait for the last lines.
const FLUSH_WAIT: Duration = Duration::from_secs(1);

static QUEUE: OnceLock<Queue> = OnceLock::new();

/// Call it once at the start of a process that runs as SYSTEM.
pub fn keep_log(process: &'static str) {
    if is_running_as_system() {
        install(process, store::append_log_line);
    }
}

/// Call it once at the start of the app, and send the folder of its settings as soon as it is
/// known. The lines wait for it. Without a folder nothing is kept.
pub fn keep_app_log() -> SyncSender<PathBuf> {
    let (folder, known) = mpsc::sync_channel(1);
    install("app", in_folder(known, store::append_app_log_line));
    folder
}

fn in_folder(known: Receiver<PathBuf>, write: impl Fn(&Path, &str)) -> impl Fn(&str) {
    let folder = LazyCell::new(move || known.recv().ok());
    move |line| {
        if let Some(folder) = &*folder {
            write(folder, line);
        }
    }
}

fn install(process: &'static str, write: impl Fn(&str) + Send + 'static) {
    let Ok(queue) = Queue::start(process, write) else {
        return;
    };
    let lines = QUEUE.get_or_init(|| queue);
    let _ = tracing::subscriber::set_global_default(LogFile {
        process,
        seen: Mutex::default(),
        write: |line: &str| lines.push(line),
    });
}

/// Call it before the process ends.
pub fn flush_log() {
    if let Some(queue) = QUEUE.get() {
        queue.flush(FLUSH_WAIT);
    }
}

/// One thread writes the lines, because a disk or the lock of the file can take any time.
/// Whoever logs something never waits for that. A line that has no room is only counted.
struct Queue {
    lines: SyncSender<String>,
    waiting: Arc<AtomicUsize>,
    dropped: Arc<AtomicUsize>,
}

impl Queue {
    fn start(process: &'static str, write: impl Fn(&str) + Send + 'static) -> io::Result<Self> {
        let (lines, receiver) = mpsc::sync_channel::<String>(MAX_WAITING_LINES);
        let queue = Self {
            lines,
            waiting: Arc::default(),
            dropped: Arc::default(),
        };
        let (waiting, dropped) = (queue.waiting.clone(), queue.dropped.clone());
        thread::Builder::new()
            .name("svc-log".into())
            .spawn(move || {
                for line in receiver {
                    let lost = dropped.swap(0, Ordering::AcqRel);
                    if lost > 0 {
                        write(&format!(
                            "ts={} {process} WARN dropped={lost}
",
                            now_unix()
                        ));
                    }
                    write(&line);
                    waiting.fetch_sub(1, Ordering::AcqRel);
                }
            })?;
        Ok(queue)
    }

    fn push(&self, line: &str) {
        self.waiting.fetch_add(1, Ordering::AcqRel);
        if self.lines.try_send(line.to_owned()).is_err() {
            self.waiting.fetch_sub(1, Ordering::AcqRel);
            self.dropped.fetch_add(1, Ordering::AcqRel);
        }
    }

    fn flush(&self, limit: Duration) {
        let end = Instant::now() + limit;
        while self.waiting.load(Ordering::Acquire) > 0 && Instant::now() < end {
            thread::sleep(Duration::from_millis(5));
        }
    }
}

struct LogFile<W> {
    process: &'static str,
    seen: Mutex<HashMap<Identifier, (Instant, u32)>>,
    write: W,
}

impl<W: Fn(&str) + Send + Sync + 'static> Subscriber for LogFile<W> {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.is_event()
            && *metadata.level() <= LevelFilter::INFO
            && metadata.target().starts_with("tailnet_desk")
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(LevelFilter::INFO)
    }

    fn event(&self, event: &Event<'_>) {
        let metadata = event.metadata();
        let now = Instant::now();
        let mut repeats = 0;
        if metadata.target() != STATE_CHANGE {
            let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((since, count)) = seen.get_mut(&metadata.callsite()) {
                if now.duration_since(*since) < QUIET {
                    *count = count.saturating_add(1);
                    return;
                }
                repeats = *count;
            }
            seen.insert(metadata.callsite(), (now, 0));
        }
        let mut line = Line(format!(
            "ts={} {} {} {}:{}",
            now_unix(),
            self.process,
            metadata.level(),
            metadata.target(),
            metadata.line().unwrap_or(0),
        ));
        event.record(&mut line);
        let mut line = line.0;
        line.truncate(line.floor_char_boundary(MAX_LINE_BYTES));
        if repeats > 0 {
            let _ = write!(line, " repeats={repeats}");
        }
        line.push('\n');
        (self.write)(&line);
    }

    // Nothing here uses spans.
    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

struct Line(String);

impl Line {
    fn add(&mut self, field: &Field, value: &str) {
        let _ = match field.name() {
            "message" => write!(self.0, " {value}"),
            name => write!(self.0, " {name}={value}"),
        };
    }
}

impl Visit for Line {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        self.add(field, &harmless(&format!("{value:?}")));
    }
    fn record_str(&mut self, field: &Field, value: &str) {
        self.add(field, &harmless(value));
    }
    fn record_i64(&mut self, field: &Field, value: i64) {
        self.add(field, &value.to_string());
    }
    fn record_u64(&mut self, field: &Field, value: u64) {
        self.add(field, &value.to_string());
    }
}

/// No line of code logs a secret on purpose. This also covers errors of other libraries,
/// which can quote the text that they could not read.
fn harmless(text: &str) -> String {
    let quote = |c: char| matches!(c, '"' | '`');
    let plain = match (text.find(quote), text.rfind(quote)) {
        (Some(first), Some(last)) => {
            let rest = if first == last { "" } else { &text[last + 1..] };
            format!("{}[...]{rest}", &text[..first])
        }
        _ => text.to_owned(),
    };
    let mut out = String::new();
    for part in plain.split_inclusive(|c: char| !c.is_ascii_alphanumeric()) {
        let word = part.trim_end_matches(|c: char| !c.is_ascii_alphanumeric());
        let digits = word.bytes().filter(u8::is_ascii_digit).count();
        let code = word.len() >= 6 && digits == word.len();
        let id = word.len() >= 16 && digits > 0 && !word.starts_with("0x");
        out.push_str(if code || id { "[...]" } else { word });
        out.extend(part[word.len()..].chars().map(|c| match c {
            c if c.is_control() => ' ',
            c => c,
        }));
    }
    out.truncate(out.floor_char_boundary(MAX_TEXT_BYTES));
    out
}

/// What `run` writes to the log of a worker.
#[cfg(test)]
pub(crate) fn logged(run: impl FnOnce()) -> Vec<String> {
    // While `tracing` knows one log only, a line that another thread without a log reaches
    // first is off for everybody.
    static SECOND: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();
    SECOND.get_or_init(|| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new()));
    let lines = Arc::new(Mutex::new(Vec::new()));
    let kept = lines.clone();
    let log = LogFile {
        process: "worker",
        seen: Mutex::default(),
        write: move |line: &str| kept.lock().unwrap().push(line.to_owned()),
    };
    tracing::subscriber::with_default(log, run);
    let lines = lines.lock().unwrap();
    lines.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_that_another_thread_reaches_first_is_kept() {
        let line = || tracing::info!("from two threads");
        let lines = logged(|| {
            std::thread::scope(|scope| scope.spawn(line).join().unwrap());
            line();
        });
        assert_eq!(lines.len(), 1, "{lines:?}");
    }

    #[test]
    fn logging_never_waits_for_the_disk_and_counts_what_is_lost() {
        let (go_on, stuck) = mpsc::channel::<()>();
        let written = Arc::new(Mutex::new(Vec::new()));
        let lines = written.clone();
        let queue = Queue::start("worker", move |line| {
            let _ = stuck.recv();
            lines.lock().unwrap().push(line.to_owned());
        })
        .unwrap();
        // The thread holds one line at most, and the others wait or have no room.
        let begun = Instant::now();
        for _ in 0..MAX_WAITING_LINES + 11 {
            queue.push(
                "line
",
            );
        }
        queue.flush(Duration::from_millis(50));
        assert!(begun.elapsed() < Duration::from_secs(5));
        assert!(written.lock().unwrap().is_empty());
        drop(go_on);
        queue.flush(Duration::from_secs(5));
        let written = written.lock().unwrap();
        let (notes, lines): (Vec<_>, Vec<_>) = written.iter().partition(|l| l.contains("dropped="));
        // One more had room if the thread had already taken the first.
        let lost = MAX_WAITING_LINES + 11 - lines.len();
        assert!(lost == 10 || lost == 11, "{lost}");
        // It can have taken the first in the middle of the loss, and then there are two notes.
        let noted: usize = notes
            .iter()
            .map(|note| {
                let (_, count) = note.split_once(" worker WARN dropped=").unwrap();
                count.trim_end().parse::<usize>().unwrap()
            })
            .sum();
        assert_eq!(noted, lost, "{notes:?}");
    }

    #[test]
    fn lines_of_the_app_wait_for_its_folder() {
        let dir = std::env::temp_dir().join(format!("tnd-app-log-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (folder, known) = mpsc::sync_channel(1);
        let queue = Queue::start("app", in_folder(known, store::append_app_log_line)).unwrap();
        queue.push("early\n");
        folder.send(dir.clone()).unwrap();
        queue.push("late\n");
        queue.flush(Duration::from_secs(5));
        let kept = std::fs::read_to_string(dir.join("app.log"));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(kept.unwrap(), "early\nlate\n");

        // The app ends before it knows the folder: nobody waits for the lines.
        let (folder, known) = mpsc::sync_channel(1);
        let queue = Queue::start("app", in_folder(known, |_, _| unreachable!())).unwrap();
        queue.push("lost\n");
        drop(folder);
        queue.flush(Duration::from_secs(5));
        assert_eq!(queue.waiting.load(Ordering::Acquire), 0);
    }

    #[test]
    fn a_warning_is_written_once_a_minute_and_debug_lines_never() {
        let lines = logged(|| {
            for _ in 0..1000 {
                tracing::warn!(monitor = 7u32, reason = %"0x80070005\nts=1", "capture paused");
            }
            tracing::debug!("not kept");
            tracing::warn!(target: "other_library", "not kept");
            tracing::warn!("{}", "x".repeat(10_000));
        });
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains(" worker WARN tailnet_desk_service::log_file::tests:"));
        assert!(lines[0].contains(" capture paused"));
        assert!(lines[0].ends_with(" monitor=7 reason=0x80070005 ts=1\n"));
        for line in &*lines {
            assert_eq!(line.matches('\n').count(), 1);
            assert!(line.len() < 2048);
        }
    }

    #[test]
    fn quoted_text_codes_and_ids_stay_out_of_the_log() {
        for (text, kept) in [
            (
                r#"invalid type: string "my \"secret\" text", expected u32 at line 1"#,
                "invalid type: string [...], expected u32 at line 1",
            ),
            ("unknown variant `abc`", "unknown variant [...]"),
            ("cut \"off", "cut [...]"),
            ("code 123456 refused", "code [...] refused"),
            ("id 0123456789abcdef0123456789abcdef.", "id [...]."),
            (
                "Zugriff verweigert ü (0x80070005)",
                "Zugriff verweigert ü (0x80070005)",
            ),
            (
                "액세스가 거부되었습니다. (os error 5)",
                "액세스가 거부되었습니다. (os error 5)",
            ),
        ] {
            assert_eq!(harmless(text), kept);
        }
        let from_a_library = serde_json::from_str::<u32>("\"849271\"").unwrap_err();
        assert!(!harmless(&from_a_library.to_string()).contains("849271"));
    }
}

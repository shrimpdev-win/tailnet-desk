//! Says in the log how the picture of every monitor is read and sent, and why not better.
use crate::log_file::STATE_CHANGE;
use std::{
    collections::{HashMap, VecDeque},
    time::{Duration, Instant},
};
use tailnet_desk_capture::{GpuVendor, PictureSource, ReadBy};

/// One monitor writes this often in a minute at most, and all of a session together.
const LINES: usize = 4;
const ALL_LINES: usize = 12;
const MINUTE: Duration = Duration::from_secs(60);

/// Why a picture was not read or encoded in the better way.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Why {
    pub reason: Option<&'static str>,
    /// The number of the Windows error, if there was one.
    pub error: Option<String>,
}

impl Why {
    pub fn new(reason: &'static str) -> Self {
        Self {
            reason: Some(reason),
            error: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SentPicture {
    pub size: (u32, u32),
    pub source: PictureSource,
    pub codec: &'static str,
    pub why: Why,
}

impl SentPicture {
    /// The number of the error alone is no change, and neither is a copy of the last image:
    /// every requested keyframe is one.
    fn same(&self, other: &Self) -> bool {
        let read = |picture: &Self| match picture.source.read {
            ReadBy::Snapshot => ReadBy::Cpu,
            read => read,
        };
        self.size == other.size
            && read(self) == read(other)
            && self.source.vendor == other.source.vendor
            && self.codec == other.codec
            && self.why.reason == other.why.reason
    }
}

#[derive(Default)]
struct Monitor {
    written: Option<SentPicture>,
    lines: VecDeque<Instant>,
    /// Pictures that differed from the written line but came too soon after others.
    skipped: u32,
}

/// Belongs to one session, so that each one says it at least once.
#[derive(Default)]
pub struct PictureLog {
    monitors: HashMap<u32, Monitor>,
    lines: VecDeque<Instant>,
}

/// Whether one more line fits into the minute before `now`.
fn room(lines: &mut VecDeque<Instant>, most: usize, now: Instant) -> bool {
    let old = |at: &Instant| now.saturating_duration_since(*at) >= MINUTE;
    while lines.front().is_some_and(old) {
        lines.pop_front();
    }
    lines.len() < most
}

impl PictureLog {
    /// A monitor that is connected again has a new number, so the old one says nothing more.
    pub fn keep(&mut self, exists: impl Fn(u32) -> bool) {
        self.monitors.retain(|id, _| exists(*id));
    }

    /// Call it for every picture that was sent. It writes only if something has changed.
    pub fn sent(&mut self, monitor: u32, now: Instant, picture: &SentPicture) {
        let kept = self.monitors.entry(monitor).or_default();
        if kept.written.as_ref().is_some_and(|old| old.same(picture)) {
            return;
        }
        if !room(&mut kept.lines, LINES, now) || !room(&mut self.lines, ALL_LINES, now) {
            kept.skipped = kept.skipped.saturating_add(1);
            return;
        }
        kept.lines.push_back(now);
        self.lines.push_back(now);
        let skipped = Some(std::mem::take(&mut kept.skipped)).filter(|n| *n > 0);
        let (width, height) = picture.size;
        tracing::info!(
            target: STATE_CHANGE,
            monitor,
            width,
            height,
            gpu = picture.source.vendor.map_or("unknown", vendor),
            read = read(picture.source.read),
            codec = picture.codec,
            reason = picture.why.reason,
            error = picture.why.error.as_deref(),
            skipped,
            "picture of a monitor"
        );
        kept.written = Some(picture.clone());
    }
}

fn vendor(vendor: GpuVendor) -> &'static str {
    vendor.as_str().unwrap_or("other")
}

fn read(read: ReadBy) -> &'static str {
    match read {
        ReadBy::Unknown => "unknown",
        ReadBy::Gpu => "gpu",
        ReadBy::Cpu => "cpu",
        ReadBy::Snapshot => "snapshot",
        ReadBy::Gdi => "gdi",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log_file::logged;

    fn picture(read: ReadBy, codec: &'static str, reason: Option<&'static str>) -> SentPicture {
        SentPicture {
            size: (2560, 1440),
            source: PictureSource {
                read,
                vendor: Some(GpuVendor::Amd),
                ..Default::default()
            },
            codec,
            why: Why {
                reason,
                error: None,
            },
        }
    }

    #[test]
    fn every_monitor_says_what_it_sends_and_why_when_that_changes() {
        let now = Instant::now();
        let lines = logged(|| {
            let mut log = PictureLog::default();
            let good = || picture(ReadBy::Gpu, "hevc-gpu", None);
            let mut bad = picture(ReadBy::Snapshot, "h264-cpu", Some("gpuCaptureRefused"));
            bad.why.error = Some("0x887A0005".into());
            for _ in 0..3 {
                log.sent(1, now, &good());
                log.sent(2, now, &bad);
            }
            // The deltas after a keyframe, and the same with another number: no news.
            bad.source.read = ReadBy::Cpu;
            bad.why.error = None;
            log.sent(2, now, &bad);
            log.sent(2, now, &good());
        });
        let said: Vec<_> = lines
            .iter()
            .map(|l| l.split_once(" picture of a monitor ").unwrap().1.trim_end())
            .collect();
        let gpu = "width=2560 height=1440 gpu=AMD read=gpu codec=hevc-gpu";
        let cpu = "width=2560 height=1440 gpu=AMD read=snapshot codec=h264-cpu \
                   reason=gpuCaptureRefused error=0x887A0005";
        assert_eq!(
            said,
            [
                format!("monitor=1 {gpu}"),
                format!("monitor=2 {cpu}"),
                format!("monitor=2 {gpu}"),
            ]
        );
    }

    #[test]
    fn a_flapping_monitor_does_not_fill_the_log_or_silence_the_others() {
        let now = Instant::now();
        let flap = |i: u64| match i % 2 {
            0 => picture(ReadBy::Gpu, "hevc-gpu", None),
            _ => picture(ReadBy::Gdi, "h264-cpu", Some("noKeptImage")),
        };
        let lines = logged(|| {
            let mut log = PictureLog::default();
            for i in 0..100 {
                log.sent(1, now + Duration::from_millis(i), &flap(i));
            }
            log.sent(2, now, &flap(0));
            // The last state is written as soon as there is room again.
            log.sent(1, now + MINUTE, &flap(0));
        });
        let of = |id: u32| {
            let monitor = format!(" monitor={id} ");
            lines.iter().filter(move |l| l.contains(&monitor))
        };
        assert_eq!((of(1).count(), of(2).count()), (LINES + 1, 1));
        let last = lines.last().unwrap();
        assert!(last.contains("codec=hevc-gpu skipped=48"), "{last}");
    }

    /// Windows gives a monitor a new number each time it is connected.
    #[test]
    fn a_monitor_that_comes_and_goes_fills_neither_the_log_nor_the_memory() {
        let now = Instant::now();
        let mut log = PictureLog::default();
        let lines = logged(|| {
            for id in 0..100 {
                log.keep(|other| other == id);
                log.sent(id, now, &picture(ReadBy::Gpu, "hevc-gpu", None));
            }
        });
        assert_eq!(lines.len(), ALL_LINES);
        assert_eq!(log.monitors.len(), 1);
        let again = logged(|| {
            log.sent(99, now + MINUTE, &picture(ReadBy::Gpu, "hevc-gpu", None));
        });
        assert_eq!(again.len(), 1);
    }
}
